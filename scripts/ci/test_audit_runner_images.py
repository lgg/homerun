import importlib.util
import subprocess
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "audit_images", Path(__file__).with_name("audit-runner-images.py")
)
audit_images = importlib.util.module_from_spec(spec)
spec.loader.exec_module(audit_images)
BASE = "sha256:" + "a" * 64
RUST = "sha256:" + "b" * 64


class ImageAuditTest(unittest.TestCase):
    def test_scans_every_digest_and_platform_without_exceptions(self):
        calls = []

        def execute(command, **kwargs):
            calls.append((command, kwargs))
            self.assertTrue(kwargs["check"])
            self.assertEqual(Path(command[command.index("--ignorefile") + 1]).read_text(), "")

        audit_images.audit(BASE, RUST, execute)
        self.assertEqual(len(calls), 4)
        self.assertEqual(
            {(args[-1], args[args.index("--platform") + 1]) for args, _ in calls},
            {(f"{audit_images.REPO}@{digest}", platform)
             for digest in (BASE, RUST) for platform in ("linux/amd64", "linux/arm64")},
        )
        self.assertTrue(all("--ignore-unfixed" not in args for args, _ in calls))

    def test_findings_or_timeout_prevent_promotion_after_all_scans(self):
        calls = []

        def execute(command, **kwargs):
            calls.append(command)
            if len(calls) == 1:
                raise subprocess.CalledProcessError(1, command)
            if len(calls) == 3:
                raise subprocess.TimeoutExpired(command, kwargs["timeout"])

        with self.assertRaisesRegex(RuntimeError, "base/linux/amd64.*rust/linux/amd64"):
            audit_images.audit(BASE, RUST, execute)
        self.assertEqual(len(calls), 4)

    def test_untrusted_tag_cannot_be_scanned_in_place_of_digest(self):
        with self.assertRaises(ValueError):
            audit_images.audit("latest", RUST, lambda *args, **kwargs: self.fail())


if __name__ == "__main__":
    unittest.main()
