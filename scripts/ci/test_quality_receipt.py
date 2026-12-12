"""Quality evidence must match the exact tested source and environment."""
import importlib.util
from pathlib import Path
import unittest

SPEC = importlib.util.spec_from_file_location(
    "quality_receipt", Path(__file__).with_name("quality-receipt.py")
)
quality = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(quality)


class QualityReceiptTests(unittest.TestCase):
    def setUp(self):
        self.evidence = {
            "schema": 1, "revision": "a" * 40, "tree": "b" * 40,
            "platform": "ubuntu-24.04", "os": "Linux", "arch": "X64",
            "image": "20261212.1", "rustc": "rustc example",
            "cargo": "cargo example", "node": "v24.0.0", "npm": "11.0.0",
        }
        self.run = {
            "id": 123, "run_attempt": 2, "head_sha": "a" * 40,
            "status": "completed", "conclusion": "success",
            "event": "workflow_dispatch", "path": ".github/workflows/ci.yml",
            "head_repository": {"full_name": quality.REPO},
            "repository": {"full_name": quality.REPO},
        }
        self.receipt = {**self.evidence, "run_id": 123, "run_attempt": 2}

    def test_exact_trusted_run_and_receipt(self):
        self.assertTrue(quality.trusted_run(self.run, self.evidence))
        self.assertTrue(quality.matches(self.receipt, self.run, self.evidence))

    def test_untrusted_or_incomplete_runs_never_reused(self):
        for changed in (
            {"head_sha": "c" * 40}, {"conclusion": "failure"},
            {"status": "in_progress"}, {"event": "pull_request_target"},
            {"path": ".github/workflows/another.yml"},
            {"head_repository": {"full_name": "other/fork"}},
            {"repository": {"full_name": "other/fork"}},
        ):
            with self.subTest(changed=changed):
                self.assertFalse(quality.trusted_run({**self.run, **changed}, self.evidence))

    def test_receipt_must_match_checkout_attempt_platform_and_tools(self):
        for key in ("revision", "tree", "platform", "os", "arch", "image",
                    "rustc", "cargo", "node", "npm", "run_id", "run_attempt"):
            with self.subTest(key=key):
                self.assertFalse(quality.matches(
                    {**self.receipt, key: "different"}, self.run, self.evidence
                ))
        self.assertFalse(quality.matches({"unavailable": True}, self.run, self.evidence))


if __name__ == "__main__":
    unittest.main()
