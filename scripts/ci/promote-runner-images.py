"""Stage, verify and promote HomeRun's two runner images without replacing version tags."""
import base64
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request

REPO = "ghcr.io/lgg/homerun-runner"
PACKAGE = "lgg/homerun-runner"
DIGEST = re.compile(r"sha256:[0-9a-f]{64}\Z")
VERSION = re.compile(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\Z")
ACCEPT = ", ".join((
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
))


def run(*args, timeout=120):
    return subprocess.check_output(args, text=True, timeout=timeout).strip()


def version(tag):
    match = VERSION.fullmatch(tag)
    return tuple(map(int, match.groups())) if match else None


def require_digest(value):
    if not DIGEST.fullmatch(value or ""):
        raise RuntimeError("Missing or invalid image digest")
    return value


def newest(tags):
    return max((tag for tag in tags if version(tag) is not None), key=version, default=None)


def trusted_release():
    recovery = os.environ.get("HOMERUN_RECOVERY_TAG")
    if recovery:
        if (os.environ["GITHUB_REPOSITORY"] != "lgg/homerun"
                or os.environ["GITHUB_REF"] != "refs/heads/master"
                or recovery != "v0.12.16"
                or os.environ.get("GITHUB_WORKFLOW_REF") !=
                "lgg/homerun/.github/workflows/release-recovery-v0.12.16.yml@refs/heads/master"):
            raise RuntimeError("Untrusted release recovery")
        tag = recovery
        expected_commit = "66206509fbc7231d2f89dbba46af4dfb71afa457"
        if run("git", "rev-parse", "HEAD") != expected_commit:
            raise RuntimeError("Recovery checkout is not the immutable release revision")
    else:
        if os.environ["GITHUB_REF_TYPE"] != "tag":
            return None, None
        tag = os.environ["GITHUB_REF_NAME"]
        expected_commit = os.environ["GITHUB_SHA"]
    if version(tag) is None:
        raise RuntimeError("Release image requires a canonical vX.Y.Z tag")
    # Refresh the public repository's refs without persisting an auth token.
    run("git", "fetch", "--tags", "origin", "+refs/heads/master:refs/remotes/origin/master")
    commit = run("git", "rev-parse", f"refs/tags/{tag}^{{commit}}")
    if commit != expected_commit:
        raise RuntimeError("Tag does not point at the triggering revision")
    run("git", "merge-base", "--is-ancestor", commit, "origin/master")
    run("python3", "scripts/ci/check-release-version.py", "--tag", tag)
    tags = run("git", "tag", "--merged", "origin/master", "--list", "v*").splitlines()
    return tag, newest(tags)


class Registry:
    def __init__(self):
        credentials = f'{os.environ["GITHUB_ACTOR"]}:{os.environ["GHCR_TOKEN"]}'
        auth = base64.b64encode(credentials.encode()).decode()
        query = urllib.parse.urlencode({"service": "ghcr.io", "scope": f"repository:{PACKAGE}:pull"})
        request = urllib.request.Request(
            "https://ghcr.io/token?" + query,
            headers={"Authorization": "Basic " + auth},
        )
        with urllib.request.urlopen(request, timeout=30) as response:
            payload = json.load(response)
        self.token = payload.get("token") or payload.get("access_token")
        if not self.token:
            raise RuntimeError("GHCR did not issue a registry token")

    def get(self, tag):
        if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}", tag):
            raise RuntimeError("Invalid image tag")
        request = urllib.request.Request(
            f"https://ghcr.io/v2/{PACKAGE}/manifests/{tag}",
            headers={"Authorization": "Bearer " + self.token, "Accept": ACCEPT},
            method="HEAD",
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                return require_digest(response.headers.get("Docker-Content-Digest"))
        except urllib.error.HTTPError as error:
            if error.code == 404:
                return None
            raise

    def put(self, tag, digest):
        digest = require_digest(digest)
        run("docker", "buildx", "imagetools", "create", "--tag", f"{REPO}:{tag}", f"{REPO}@{digest}")
        if self.get(tag) != digest:
            raise RuntimeError(f"Published digest verification failed for {tag}")


def immutable_pair(registry, tag, base, rust):
    desired = ((tag, base), ("rust-" + tag, rust))
    current = [(name, registry.get(name), digest) for name, digest in desired]
    if any(old is not None and old != digest for name, old, digest in current):
        raise RuntimeError("Existing versioned image identity differs; refusing overwrite")
    for name, old, digest in current:
        if old is None:
            registry.put(name, digest)


def publish_pair_pointer(registry, rust):
    """The Rust image labels identify the exact base index. Resolve once."""
    rust = require_digest(rust)
    if registry.get("paired") != rust:
        registry.put("paired", rust)
    if registry.get("paired") != rust:
        raise RuntimeError("Published pair pointer verification failed")


def floating_pair(registry, base, rust):
    desired = (("ubuntu-24.04", base), ("rust", rust))
    previous = {name: registry.get(name) for name, _ in desired}
    try:
        for name, digest in desired:
            if previous[name] != digest:
                registry.put(name, digest)
        if any(registry.get(name) != digest for name, digest in desired):
            raise RuntimeError("Floating image verification failed")
    except Exception:
        # OCI does not offer a multi-tag transaction. Restore previous aliases
        # when available; a first publication may need explicit retry.
        for name, old in previous.items():
            if old is not None:
                try:
                    if registry.get(name) != old:
                        registry.put(name, old)
                except Exception as error:
                    print(f"Rollback failed for {name}: {error}", file=sys.stderr)
        raise


def prepare():
    tag, _ = trusted_release()
    base = rust = None
    if tag:
        registry = Registry()
        base, rust = registry.get(tag), registry.get("rust-" + tag)
        if rust and not base:
            raise RuntimeError("Existing versioned Rust image has no matching base; manual inspection required")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        print(f"base_digest={base or ''}", file=output)
        print(f"rust_digest={rust or ''}", file=output)


def smoke():
    base = require_digest(os.environ["BASE_DIGEST"])
    rust = require_digest(os.environ["RUST_DIGEST"])
    for platform in ("linux/amd64", "linux/arm64"):
        for digest, is_rust in ((base, False), (rust, True)):
            image = f"{REPO}@{digest}"
            # Resolve the platform-specific immutable manifest before inspecting.
            # Older Docker clients do not support image inspect --platform.
            index = json.loads(run("docker", "buildx", "imagetools", "inspect", "--raw", image))
            os_name, architecture = platform.split("/")
            children = [
                entry["digest"] for entry in index["manifests"]
                if entry.get("platform", {}).get("os") == os_name
                and entry.get("platform", {}).get("architecture") == architecture
            ]
            if len(children) != 1:
                raise RuntimeError(f"Expected exactly one image manifest for {platform}")
            image = f"{REPO}@{require_digest(children[0])}"
            run("docker", "pull", "--platform", platform, image, timeout=600)
            actual = run("docker", "image", "inspect", "--format", "{{.Os}}/{{.Architecture}}", image)
            if actual != platform:
                raise RuntimeError(f"Pulled image platform mismatch: {actual}")
            if is_rust:
                label = run("docker", "image", "inspect", "--format",
                            '{{ index .Config.Labels "org.opencontainers.image.base.digest" }}', image)
                if label != base:
                    raise RuntimeError(f"Rust image has no verified base digest for {platform}")
            check = 'test "$(id -u)" != 0 && git --version && node --version && python3 --version && ldd --version'
            if is_rust:
                check += " && cargo --version && rustc --version && rustfmt --version && cargo clippy --version"
            run("docker", "run", "--rm", "--platform", platform, "--network", "none",
                "--entrypoint", "/bin/sh", image, "-ec", check, timeout=120)
            print(f"Smoke passed: {platform} {digest}")


def promote():
    base = require_digest(os.environ["BASE_DIGEST"])
    rust = require_digest(os.environ["RUST_DIGEST"])
    tag, latest = trusted_release()
    if tag is None:
        print("Manual branch run: candidate digests only; release aliases unchanged.")
        return
    registry = Registry()
    immutable_pair(registry, tag, base, rust)
    if tag != latest:
        print(f"Older release {tag}: floating aliases unchanged (newest: {latest}).")
        return
    # Commit the coherent pair before touching convenience aliases.
    publish_pair_pointer(registry, rust)
    floating_pair(registry, base, rust)


if __name__ == "__main__":
    command = {"prepare": prepare, "smoke": smoke, "promote": promote}
    if len(sys.argv) != 2 or sys.argv[1] not in command:
        raise SystemExit("usage: promote-runner-images.py prepare|smoke|promote")
    command[sys.argv[1]]()
