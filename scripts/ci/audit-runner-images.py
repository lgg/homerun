"""Fail closed on scanner failure or HIGH/CRITICAL findings before promotion."""
import os
import re
import subprocess
import tempfile
from pathlib import Path

REPO = "ghcr.io/lgg/homerun-runner"
DIGEST = re.compile(r"sha256:[0-9a-f]{64}\Z")


def audit(base, rust, execute=subprocess.run):
    if not all(DIGEST.fullmatch(value or "") for value in (base, rust)):
        raise ValueError("Both immutable image digests are required")
    # Use explicit remote source and architecture so a host-local image cannot
    # accidentally substitute its own architecture for the other manifest.
    with tempfile.TemporaryDirectory(prefix="homerun-image-audit-") as directory:
        ignore = Path(directory) / "empty.ignore"
        ignore.touch()
        failures = []
        for kind, digest in (("base", base), ("rust", rust)):
            for platform in ("linux/amd64", "linux/arm64"):
                command = [
                    "trivy", "image", "--image-src", "remote",
                    "--platform", platform, "--scanners", "vuln",
                    "--severity", "HIGH,CRITICAL", "--exit-code", "1",
                    "--ignorefile", str(ignore), "--timeout", "10m",
                    f"{REPO}@{digest}",
                ]
                try:
                    execute(command, cwd=directory, check=True, timeout=660)
                except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
                    failures.append(f"{kind}/{platform}: {type(error).__name__}")
        if failures:
            raise RuntimeError("Image audit failed: " + "; ".join(failures))


if __name__ == "__main__":
    audit(os.environ["BASE_DIGEST"], os.environ["RUST_DIGEST"])
