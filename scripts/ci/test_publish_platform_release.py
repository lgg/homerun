"""Regression tests for the platform release selection and artifact gate."""

import importlib.util
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    "publish_platform_release", Path(__file__).with_name("publish-platform-release.py")
)
publisher = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(publisher)


class ReleaseSelectionTests(unittest.TestCase):
    def setUp(self):
        self.tag = "v0.12.16"
        self.sha = "a" * 40
        self.success = {
            "id": 7,
            "head_sha": self.sha,
            "head_branch": self.tag,
            "head_repository": {"full_name": publisher.REPO},
            "event": "workflow_dispatch",
            "status": "completed",
            "conclusion": "success",
        }

    def select(self, runs, artifacts):
        return publisher.select_run(
            runs, self.tag, self.sha, ["package"], lambda _: artifacts
        )

    def test_selects_success_for_exact_revision_only(self):
        artifact = {"name": "package", "expired": False, "size_in_bytes": 100}
        candidates = [
            dict(self.success, id=1, head_sha="b" * 40),
            dict(self.success, id=2, conclusion="cancelled"),
            dict(self.success, id=3, status="in_progress"),
            dict(self.success, id=4, head_repository={"full_name": "other/fork"}),
            dict(self.success, id=5, head_branch="master"),
            dict(self.success, id=6, event="pull_request"),
            self.success,
        ]
        self.assertEqual(self.select(candidates, [artifact]), 7)

    def test_rejects_missing_expired_and_empty_artifacts(self):
        for artifacts in (
            [],
            [{"name": "package", "expired": True, "size_in_bytes": 100}],
            [{"name": "package", "expired": False, "size_in_bytes": 0}],
        ):
            self.assertIsNone(self.select([self.success], artifacts))

    def test_cancelled_run_does_not_invalidate_other_successful_attempt(self):
        artifact = {"name": "package", "expired": False, "size_in_bytes": 100}
        cancelled = dict(self.success, id=8, conclusion="cancelled")
        self.assertEqual(self.select([cancelled, self.success], [artifact]), 7)

    def test_recovery_reuses_success_or_dispatches_only_missing_artifacts(self):
        artifact = {"name": "package", "expired": False, "size_in_bytes": 100}
        cancelled = dict(self.success, id=8, conclusion="cancelled")
        active = dict(self.success, id=9, status="queued", conclusion=None)
        decide = publisher.recovery_action
        self.assertEqual(
            decide([cancelled, self.success], self.tag, self.sha, ["package"], lambda _: [artifact]),
            ("ready", None),
        )
        self.assertEqual(
            decide([active, self.success], self.tag, self.sha, ["package"], lambda _: []),
            ("active", None),
        )
        self.assertEqual(
            decide([self.success], self.tag, self.sha, ["package"], lambda _: []),
            ("dispatch", None),
        )
        self.assertEqual(
            decide([cancelled], self.tag, self.sha, ["package"], lambda _: []),
            ("retry", 8),
        )

    def test_newer_published_release_prevents_latest_regression(self):
        older = {"tag_name": "v0.12.15", "draft": False, "prerelease": False}
        newer = dict(older, tag_name="v0.12.17")
        self.assertFalse(publisher.has_newer_release([older], self.tag))
        self.assertFalse(publisher.has_newer_release([dict(newer, draft=True)], self.tag))
        self.assertTrue(publisher.has_newer_release([older, newer], self.tag))

    def test_requires_exact_nonempty_files(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)
            (path / "package.zip").write_bytes(b"data")
            self.assertEqual(set(publisher.collect_files(path, ["package.zip"])), {"package.zip"})
            with self.assertRaises(RuntimeError):
                publisher.collect_files(path, ["another.zip"])
            (path / "package.zip").write_bytes(b"")
            with self.assertRaises(RuntimeError):
                publisher.collect_files(path, ["package.zip"])

    def test_platform_asset_contract(self):
        names = [
            name.format(tag=self.tag, version=self.tag[1:])
            for artifacts in publisher.PLATFORMS.values()
            for templates in artifacts.values()
            for name in templates
        ]
        self.assertEqual(len(publisher.PLATFORMS), 4)
        self.assertEqual(len(names), 11)
        self.assertEqual(len(set(names)), 11)


if __name__ == "__main__":
    unittest.main()
