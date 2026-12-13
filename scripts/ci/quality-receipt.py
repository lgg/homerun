#!/usr/bin/env python3
"""Content-addressed CI and package evidence; commit IDs are provenance only."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import tomllib

REPO = "lgg/homerun"
PLATFORMS = {
    "windows-2022": ("Windows x64", "release-windows.yml"),
    "ubuntu-24.04": ("Ubuntu x64", "release-linux.yml"),
    "macos-26": ("macOS ARM64", "release-macos-arm64.yml"),
    "macos-15-intel": ("macOS Intel", "release-macos-intel.yml"),
}
HEX = re.compile(r"[0-9a-f]{64}\Z")
VERSION = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\Z")
DOCS = {
    "README.md", "CHANGELOG.md", "CONTRIBUTING.md", "SECURITY.md",
    "CODE_OF_CONDUCT.md", "AGENTS.md", ".github/PULL_REQUEST_TEMPLATE.md",
}
PUBLICATION_ONLY = {
    ".github/workflows/release-build.yml", ".github/workflows/release-please.yml",
    ".github/workflows/release-recovery-v0.12.16.yml",
    ".github/workflows/coverage-badge.yml",
    ".github/workflows/docker-runner-image.yml", "release-please-config.json",
    "scripts/ci/publish-platform-release.py", "scripts/ci/test_publish_platform_release.py",
    "scripts/ci/promote-runner-images.py", "scripts/ci/test_promote_runner_images.py",
    "scripts/ci/audit-runner-images.py", "scripts/ci/test_audit_runner_images.py",
}
PACKAGE_ONLY = {
    "scripts/ci/smoke-packages.py", "scripts/ci/test_smoke_packages.py",
    *(".github/workflows/" + workflow for _, workflow in PLATFORMS.values()),
}
VERSION_FILES = {
    ".release-please-manifest.json", "Cargo.toml", "Cargo.lock",
    "apps/desktop/package.json", "apps/desktop/package-lock.json",
    "apps/desktop/src-tauri/Cargo.toml", "apps/desktop/src-tauri/Cargo.lock",
    "apps/desktop/src-tauri/tauri.conf.json",
}


def command(*args):
    return subprocess.check_output(args, text=True, timeout=120).strip()


def git_bytes(*args):
    return subprocess.check_output(("git", *args), timeout=120)


def version_at(revision):
    version = json.loads(git_bytes("show", revision + ":.release-please-manifest.json"))["."]
    if not VERSION.fullmatch(version):
        raise ValueError("Noncanonical application version")
    return version


def excluded(path, kind):
    if path in DOCS or (
        path.endswith(".md") and path.startswith(("docs/", "blog/", "examples/", ".github/ISSUE_TEMPLATE/"))
    ):
        return True
    if path in PUBLICATION_ONLY or path.startswith("docker/"):
        return True
    if path.startswith("scripts/ci/test_") and path.endswith(".py"):
        return True
    if kind == "quality" and (path in PACKAGE_ONLY or path.startswith(".github/actions/package-")):
        return True
    return False


def normalized_version(path, data, version):
    """Only these first-party version fields are not application logic inputs."""
    if path not in VERSION_FILES:
        return data
    obj = json.loads(data) if path.endswith(".json") else tomllib.loads(data.decode("utf-8"))

    def normalize(mapping, key):
        if mapping[key] != version:
            raise ValueError(f"Unsynchronized version in {path}")
        mapping[key] = "0.0.0"

    if path == ".release-please-manifest.json":
        normalize(obj, ".")
    elif path == "Cargo.toml":
        normalize(obj["workspace"]["package"], "version")
    elif path.endswith("Cargo.toml"):
        normalize(obj["package"], "version")
    elif path.endswith("Cargo.lock"):
        names = {"homerun", "homerund", "test-utils"} if path == "Cargo.lock" else {"homerun-app"}
        seen = set()
        for entry in obj["package"]:
            if entry["name"] in names and "source" not in entry:
                normalize(entry, "version")
                seen.add(entry["name"])
        if seen != names:
            raise ValueError(f"Missing first-party lock entry in {path}")
    else:
        normalize(obj, "version")
        if path.endswith("package-lock.json"):
            normalize(obj["packages"][""], "version")
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode()


# One schema migration, not a release/SHA allowlist. The old native gate
# differs only by moving repository checks and Python policy tests into their
# own mandatory job. An unreviewed workflow/gate change cannot adopt v1.
MIGRATION_WIRING = {
    ".github/workflows/ci.yml",
    ".github/actions/quality/action.yml",
    "scripts/ci/quality-receipt.py",
    "scripts/ci/test_quality_receipt.py",
}
# These are the only two old gate steps relocated to the independent
# repository job. Compare the remaining gate source byte-for-byte.
LEGACY_MOVED_STEPS = (
    "    - name: Release orchestration regression tests\n"
    "      shell: bash\n"
    "      run: python3 -m unittest discover -s scripts/ci -p 'test_*.py'\n",
    "    - name: Repository checks\n"
    "      if: always() && !cancelled() && runner.os == 'Linux'\n"
    "      shell: bash\n"
    "      run: |\n"
    "        pipx install pre-commit\n"
    "        # The workspace formatter already ran as a mandatory check above.\n"
    "        SKIP=no-commit-to-branch,cargo-test,cargo-clippy,cargo-fmt pre-commit run --all-files --show-diff-on-failure\n",
)


def relocated_gate(old, new):
    for step in LEGACY_MOVED_STEPS:
        if old.count(step) != 1:
            return False
        old = old.replace(step, "", 1)
    return old == new


def policy_compatible(old_revision, new_revision):
    def source(revision, path):
        return git_bytes("show", revision + ":" + path).decode("utf-8")

    gate = ".github/actions/quality/action.yml"
    workflow = ".github/workflows/ci.yml"
    if not relocated_gate(source(old_revision, gate), source(new_revision, gate)):
        return False
    old, new = source(old_revision, workflow), source(new_revision, workflow)
    global_env = re.compile(r"(?m)^env:\n(.*?)(?=\n\njobs:)", re.DOTALL)
    previous, current = global_env.search(old), global_env.search(new)
    if previous is None or current is None or previous.group(1) != current.group(1):
        return False
    # The v1 workflow had an unconditional native composite; the current
    # wrapper delegates only to that same composite, with no step-local env.
    if "      - uses: ./.github/actions/quality\n" not in old:
        return False
    step = new.split("      - name: Quality gates\n", 1)
    if len(step) != 2:
        return False
    native = step[1].split("\n      - ", 1)[0]
    return "uses: ./.github/actions/quality" in native and "\n        env:" not in native


def fingerprint(revision, kind, migration=False):
    if kind not in ("quality", "package"):
        raise ValueError("Unknown fingerprint kind")
    # Resolve first, so untrusted ref strings cannot be interpreted as Git flags.
    revision = command("git", "rev-parse", "--verify", revision + "^{commit}")
    version = version_at(revision)
    digest = hashlib.sha256(f"homerun-input-v2:{kind}\0".encode())
    for item in git_bytes("ls-tree", "-r", "-z", revision).split(b"\0"):
        if not item:
            continue
        meta, name = item.split(b"\t", 1)
        mode, object_type, oid = meta.split(b" ")
        path = name.decode("utf-8")
        if excluded(path, kind) or (migration and path in MIGRATION_WIRING):
            continue
        if kind == "quality" and path in VERSION_FILES:
            value = hashlib.sha256(normalized_version(path, git_bytes("show", revision + ":" + path), version)).hexdigest().encode()
        else:
            value = oid
        digest.update(mode + b" " + object_type + b" " + value + b"\t" + name + b"\0")
    return digest.hexdigest()


def tools():
    return {
        "rustc": command("rustc", "-vV"),
        "cargo": command("cargo", "-V"),
        "node": command("node", "--version"),
        "npm": command("npm.cmd" if os.name == "nt" else "npm", "--version"),
    }


def artifact_name(kind, platform, key):
    if platform not in PLATFORMS or not HEX.fullmatch(key):
        raise ValueError("Invalid receipt identity")
    return f"{kind}-receipt-{platform}-{key}"


def pages(endpoint, key):
    return [
        item for page in json.loads(command("gh", "api", "--paginate", "--slurp", endpoint))
        for item in page[key]
    ]


def trusted_run(run, platform):
    _, workflow = PLATFORMS[platform]
    return (
        run.get("event") in ("workflow_dispatch", "pull_request", "push")
        and run.get("path") in (".github/workflows/ci.yml", ".github/workflows/" + workflow)
        and (run.get("head_repository") or {}).get("full_name") == REPO
        and (run.get("repository") or {}).get("full_name") == REPO
        and type(run.get("id")) is int
    )


def matches(receipt, run, kind, platform, key, version=None, required_tools=None):
    if not isinstance(receipt, dict):
        return False
    return (
        receipt.get("schema") == 2
        and receipt.get("kind") == kind
        and receipt.get("platform") == platform
        and receipt.get("fingerprint") == key
        and receipt.get("run_id") == run["id"]
        and type(receipt.get("run_attempt")) is int
        and 0 < receipt["run_attempt"] <= run.get("run_attempt", 0)
        and receipt.get("workflow_head") == run.get("head_sha")
        and isinstance(receipt.get("revision"), str)
        and bool(re.fullmatch(r"[0-9a-f]{40}", receipt["revision"]))
        and (kind != "package" or receipt.get("version") == version)
        and (required_tools is None or receipt.get("tools") == required_tools)
    )


def verified_job(jobs, kind, platform, migrated=False):
    label, _ = PLATFORMS[platform]
    names = {f"Quality ({label})", f"Quality and build ({label})"}
    for job in jobs:
        if job.get("name") not in names or job.get("status") != "completed":
            continue
        passed = {step["name"] for step in job.get("steps", []) if step.get("conclusion") == "success"}
        if kind == "quality":
            required = {"Upload verified quality receipt"}
            required.update({"Adopt verified legacy quality evidence"} if migrated else
                            {"Quality gates", "Record verified quality evidence"})
            if required <= passed:
                return True
        elif job.get("conclusion") == "success" and {
            "Build and smoke-check release packages", "Record verified package evidence",
            "Upload verified package receipt",
        } <= passed:
            return True
    return False


def package_paths(platform, version):
    """The actual package output paths are part of the artifact contract."""
    tag = "v" + version
    desktop = Path("apps/desktop/src-tauri/target")
    if platform == "windows-2022":
        return {
            "cli-windows-x64": [Path(f"homerun-{tag}-x86_64-pc-windows-msvc.zip")],
            "HomeRun-windows-x64-portable": [Path(f"HomeRun_{version}_x64-portable.zip")],
            "HomeRun-windows-x64-msi": [desktop / f"release/bundle/msi/HomeRun_{version}_x64_en-US.msi"],
            "HomeRun-windows-x64-nsis": [desktop / f"release/bundle/nsis/HomeRun_{version}_x64-setup.exe"],
        }
    if platform == "ubuntu-24.04":
        return {"HomeRun-linux-x64": [Path("ci-output") / name for name in (
            f"homerun-{tag}-x86_64-unknown-linux-gnu.tar.gz",
            f"HomeRun_{version}_amd64.AppImage", f"HomeRun_{version}_amd64.deb",
        )]}
    arch = "aarch64" if platform == "macos-26" else "x86_64"
    dmg_arch = "aarch64" if arch == "aarch64" else "x64"
    return {
        f"cli-{arch}": [Path(f"homerun-{tag}-{arch}-apple-darwin.tar.gz")],
        f"HomeRun-{arch}": [desktop / f"{arch}-apple-darwin/release/bundle/dmg/HomeRun_{version}_{dmg_arch}.dmg"],
    }


def artifact_identities(items, required):
    result = {}
    for name in required:
        matches = [item for item in items if item.get("name") == name
                   and not item.get("expired") and item.get("size_in_bytes", 0) > 0]
        if len(matches) != 1:
            return None
        item = matches[0]
        if type(item.get("id")) is not int or not re.fullmatch(r"sha256:[0-9a-f]{64}", item.get("digest") or ""):
            return None
        result[name] = {"id": item["id"], "digest": item["digest"], "size": item["size_in_bytes"]}
    return result


def package_evidence(platform, version, run_id):
    paths = package_paths(platform, version)
    files = {}
    for group in paths.values():
        for path in group:
            if path.is_symlink() or not path.is_file() or path.stat().st_size == 0:
                raise RuntimeError(f"Missing package output: {path}")
            with path.open("rb") as stream:
                files[path.name] = hashlib.file_digest(stream, "sha256").hexdigest()
    for attempt in range(5):
        artifacts = pages(f"repos/{REPO}/actions/runs/{run_id}/artifacts?per_page=100", "artifacts")
        identities = artifact_identities(artifacts, paths)
        if identities is not None:
            return {"artifacts": identities, "files": files}
        if attempt < 4:
            time.sleep(2)
    raise RuntimeError("Uploaded package artifacts not visible with immutable identities")


def find_receipt(kind, platform, key, version=None, required_tools=None,
                 required_artifacts=(), with_receipt=False):
    if os.environ.get("GITHUB_REPOSITORY") != REPO:
        return None
    name = artifact_name(kind, platform, key)
    # The content key is indexed in the artifact name. Do not scan commit history,
    # guess a PR merge SHA, or download receipts for unrelated code.
    artifacts = pages(f"repos/{REPO}/actions/artifacts?name={name}&per_page=100", "artifacts")
    for artifact in artifacts:
        run_id = (artifact.get("workflow_run") or {}).get("id")
        if artifact.get("name") != name or artifact.get("expired") or artifact.get("size_in_bytes", 0) <= 0 or type(run_id) is not int:
            continue
        try:
            run = json.loads(command("gh", "api", f"repos/{REPO}/actions/runs/{run_id}"))
            if not trusted_run(run, platform):
                continue
            with tempfile.TemporaryDirectory(prefix="homerun-receipt-") as directory:
                command("gh", "run", "download", str(run_id), "--repo", REPO, "--name", name, "--dir", directory)
                path = Path(directory, f"homerun-{kind}-receipt.json")
                if path.is_symlink() or not path.is_file() or path.stat().st_size > 32768:
                    continue
                receipt = json.loads(path.read_text(encoding="utf-8"))
            if not matches(receipt, run, kind, platform, key, version, required_tools):
                continue
            attempt = receipt["run_attempt"]
            jobs = pages(f"repos/{REPO}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100", "jobs")
            if not verified_job(jobs, kind, platform, migrated=bool(receipt.get("legacy_source"))):
                continue
            if required_artifacts:
                retained = pages(f"repos/{REPO}/actions/runs/{run_id}/artifacts?per_page=100", "artifacts")
                names = {item["name"] for item in retained if not item["expired"] and item["size_in_bytes"] > 0}
                if not set(required_artifacts) <= names:
                    continue
                if kind == "package":
                    identities = artifact_identities(retained, required_artifacts)
                    expected_files = {path.name for paths in package_paths(platform, version).values() for path in paths}
                    files = receipt.get("files")
                    if (identities is None or identities != receipt.get("artifacts")
                            or not isinstance(files, dict) or set(files) != expected_files
                            or not all(isinstance(value, str) and HEX.fullmatch(value) for value in files.values())):
                        continue
            return (run_id, receipt) if with_receipt else run_id
        except (ValueError, KeyError, TypeError) as error:
            print(f"::notice::Invalid {kind} evidence from run {run_id}: {error}")
        # A transport/API failure is not proof that no evidence exists.
        # Fail closed instead of launching another expensive build.
    return None


def compatible_legacy_revision(receipt, revision):
    tested_tree = receipt.get("tree", "")
    if not re.fullmatch(r"[0-9a-f]{40}", tested_tree):
        return None
    # A PR's synthetic merge commit can disappear; its identical tree is
    # retained by the actual merge commit. Match the tested tree, not PR head.
    candidates = command("git", "log", "--all", "--format=%H %T").splitlines()
    for line in candidates:
        commit, tree = line.split()
        if tree != tested_tree:
            continue
        if not policy_compatible(commit, revision):
            continue
        if fingerprint(commit, "quality", migration=True) == fingerprint(revision, "quality", migration=True):
            return commit
    return None


def find_legacy_quality(platform, revision, required_tools=None, required_artifacts=()):
    if os.environ.get("GITHUB_REPOSITORY") != REPO:
        return None
    name = f"quality-receipt-{platform}"
    artifacts = pages(f"repos/{REPO}/actions/artifacts?name={name}&per_page=100", "artifacts")
    for artifact in artifacts:
        run_id = (artifact.get("workflow_run") or {}).get("id")
        if artifact.get("name") != name or artifact.get("expired") or artifact.get("size_in_bytes", 0) <= 0 or type(run_id) is not int:
            continue
        run = json.loads(command("gh", "api", f"repos/{REPO}/actions/runs/{run_id}"))
        if not trusted_run(run, platform) or run.get("path") != ".github/workflows/ci.yml":
            continue
        with tempfile.TemporaryDirectory(prefix="homerun-legacy-") as directory:
            command("gh", "run", "download", str(run_id), "--repo", REPO, "--name", name, "--dir", directory)
            path = Path(directory, "homerun-quality-receipt.json")
            if path.is_symlink() or not path.is_file() or path.stat().st_size > 32768:
                continue
            receipt = json.loads(path.read_text(encoding="utf-8"))
        if (receipt.get("schema") != 1 or receipt.get("run_id") != run_id
                or receipt.get("platform") != platform or not receipt.get("image")
                or type(receipt.get("run_attempt")) is not int
                or not 0 < receipt["run_attempt"] <= run.get("run_attempt", 0)):
            continue
        tool_versions = {key: receipt.get(key) for key in ("rustc", "cargo", "node", "npm")}
        if not all(isinstance(value, str) and value for value in tool_versions.values()):
            continue
        if required_tools is not None and tool_versions != required_tools:
            continue
        jobs = pages(f"repos/{REPO}/actions/runs/{run_id}/attempts/{receipt['run_attempt']}/jobs?per_page=100", "jobs")
        label, _ = PLATFORMS[platform]
        required = {"Run ./.github/actions/quality", "Record verified revision and environment", "Upload quality receipt"}
        if not any(job.get("name") == f"Quality ({label})" and job.get("status") == "completed"
                   and job.get("conclusion") == "success"
                   and required <= {step["name"] for step in job.get("steps", []) if step.get("conclusion") == "success"}
                   for job in jobs):
            continue
        source = compatible_legacy_revision(receipt, revision)
        if source is None:
            continue
        if required_artifacts:
            retained = pages(f"repos/{REPO}/actions/runs/{run_id}/artifacts?per_page=100", "artifacts")
            names = {item["name"] for item in retained if not item["expired"] and item["size_in_bytes"] > 0}
            if not set(required_artifacts) <= names:
                continue
        return {
            "run_id": run_id, "run_attempt": receipt["run_attempt"], "revision": source,
            "tested_tree": receipt["tree"], "tools": tool_versions, "image": receipt["image"],
            "os": receipt["os"], "arch": receipt["arch"],
            "target_key": fingerprint(revision, "quality"),
        }
    return None


def output(**values):
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as file:
        for key, value in values.items():
            file.write(f"{key}={value}\n")


def record(kind, legacy=None):
    platform = os.environ["QUALITY_PLATFORM"]
    revision = command("git", "rev-parse", "HEAD")
    if revision != os.environ["GITHUB_SHA"]:
        raise RuntimeError("Receipt must describe the actual triggering checkout")
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))
    workflow_head = event["pull_request"]["head"]["sha"] if os.environ["GITHUB_EVENT_NAME"] == "pull_request" else revision
    key = fingerprint(revision, kind)
    receipt = {
        "schema": 2, "kind": kind, "fingerprint": key, "platform": platform,
        "revision": revision, "workflow_head": workflow_head,
        "tree": command("git", "rev-parse", "HEAD^{tree}"),
        "version": version_at(revision), "tools": legacy["tools"] if legacy else tools(),
        "image": legacy["image"] if legacy else os.environ.get("ImageVersion", ""),
        "os": os.environ["RUNNER_OS"], "arch": os.environ["RUNNER_ARCH"],
        "run_id": int(os.environ["GITHUB_RUN_ID"]), "run_attempt": int(os.environ["GITHUB_RUN_ATTEMPT"]),
    }
    expected_platform = {
        "windows-2022": ("Windows", "X64"), "ubuntu-24.04": ("Linux", "X64"),
        "macos-26": ("macOS", "ARM64"), "macos-15-intel": ("macOS", "X64"),
    }
    if (receipt["os"], receipt["arch"]) != expected_platform[platform]:
        raise RuntimeError("Unexpected runner OS or architecture")
    if legacy:
        if legacy["target_key"] != key or (legacy["os"], legacy["arch"]) != (receipt["os"], receipt["arch"]):
            raise RuntimeError("Legacy proof does not match the current tested inputs")
        receipt["legacy_source"] = {name: legacy[name] for name in ("run_id", "run_attempt", "revision", "tested_tree")}
    if kind == "package":
        receipt.update(package_evidence(platform, receipt["version"], receipt["run_id"]))
    Path(os.environ["RUNNER_TEMP"], f"homerun-{kind}-receipt.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    output(name=artifact_name(kind, platform, key))


def reuse(kind, check_tools=False):
    run_id = None
    legacy = None
    try:
        platform = os.environ["QUALITY_PLATFORM"]
        key = fingerprint("HEAD", kind)
        version = version_at("HEAD")
        # Package callers supply the exact platform artifact contract.
        required = os.environ.get("PACKAGE_ARTIFACTS", "").split() if kind == "package" else []
        if kind == "package" and not required:
            raise ValueError("Missing package artifact contract")
        required_tools = tools() if check_tools else None
        run_id = find_receipt(kind, platform, key, version, required_tools, required)
        if run_id is None and kind == "quality":
            legacy = find_legacy_quality(platform, "HEAD", required_tools)
            if legacy:
                run_id = legacy["run_id"]
                Path(os.environ["RUNNER_TEMP"], "homerun-legacy-evidence.json").write_text(json.dumps(legacy), encoding="utf-8")
    except (ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError) as error:
        raise RuntimeError("Cannot establish evidence availability; refusing redundant work") from error
    output(reused="true" if run_id is not None else "false", run_id=run_id or "",
           legacy="true" if legacy is not None else "false")
    if run_id is not None:
        print(f"Verified {kind} reused from run {run_id} by content fingerprint.")
    else:
        print(f"No verified {kind} evidence; execute the missing work.")


def reuse_coverage():
    platform = "ubuntu-24.04"
    key = fingerprint("HEAD", "quality")
    required = ("measured-coverage",)
    run_id = find_receipt("quality", platform, key, required_artifacts=required)
    if run_id is None:
        legacy = find_legacy_quality(platform, "HEAD", required_artifacts=required)
        if legacy:
            run_id = legacy["run_id"]
    output(reused="true" if run_id is not None else "false", run_id=run_id or "")


def candidate():
    version = version_at("HEAD")
    base = os.environ.get("PR_BASE_SHA", "")
    requested = os.environ.get("PACKAGE_REQUESTED") == "true"
    if base:
        requested = tuple(map(int, version.split("."))) > tuple(map(int, version_at(base).split(".")))
    output(version=version, tag="v" + version, package="true" if requested else "false",
           quality=fingerprint("HEAD", "quality"), package_key=fingerprint("HEAD", "package"))


if __name__ == "__main__":
    action = sys.argv[1:]
    if action == ["record"]:
        record("quality")
    elif action == ["record-package"]:
        record("package")
    elif action == ["adopt"]:
        legacy = json.loads(Path(os.environ["RUNNER_TEMP"], "homerun-legacy-evidence.json").read_text(encoding="utf-8"))
        record("quality", legacy=legacy)
    elif action == ["reuse"]:
        reuse("quality")
    elif action == ["reuse", "--tools"]:
        reuse("quality", check_tools=True)
    elif action == ["reuse-package"]:
        reuse("package")
    elif action == ["reuse-coverage"]:
        reuse_coverage()
    elif action == ["candidate"]:
        candidate()
    elif action == ["identity"]:
        output(quality=fingerprint("HEAD", "quality"), package_key=fingerprint("HEAD", "package"))
    else:
        raise SystemExit("Unknown evidence command")
