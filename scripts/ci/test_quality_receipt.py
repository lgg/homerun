"""Regression tests for content-based CI and release evidence."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location("quality_receipt", Path(__file__).with_name("quality-receipt.py"))
quality = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(quality)


class FingerprintTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        old = Path.cwd()
        self.addCleanup(os.chdir, old)
        os.chdir(self.temp.name)
        self.git("init", "-q")
        self.git("config", "user.email", "test@example.invalid")
        self.git("config", "user.name", "Test")
        self.write(".release-please-manifest.json", '{"." : "1.2.3"}')
        self.write("README.md", "readme")
        self.write("docs/guide.md", "guide")
        self.write("crates/app/src/main.rs", "fn main() {}")
        self.write("apps/desktop/package.json", '{"version":"1.2.3","dependencies":{"a":"1"}}')
        self.write("apps/desktop/package-lock.json", '{"version":"1.2.3","packages":{"":{"version":"1.2.3"},"node_modules/a":{"version":"1"}}}')
        self.commit()

    def git(self, *args):
        return subprocess.check_output(["git", *args], text=True).strip()

    def write(self, name, content):
        path = Path(name)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")

    def commit(self):
        self.git("add", ".")
        self.git("commit", "-qm", "fixture", "--allow-empty")
        return self.git("rev-parse", "HEAD")

    def keys(self, revision="HEAD"):
        return tuple(quality.fingerprint(revision, kind) for kind in ("quality", "package"))

    def test_commit_and_documentation_do_not_invalidate_evidence(self):
        before = self.keys()
        self.commit()
        self.write("README.md", "new documentation")
        self.write("docs/guide.md", "new guide")
        self.commit()
        self.assertEqual(self.keys(), before)

    def test_real_merge_tree_change_invalidates_evidence(self):
        before = self.keys()
        self.write("crates/app/src/main.rs", "fn main() { panic!() }")
        self.commit()
        self.assertNotEqual(self.keys()[0], before[0])
        self.assertNotEqual(self.keys()[1], before[1])

    def test_first_party_version_only_requires_new_package_not_full_tests(self):
        before = self.keys()
        self.write(".release-please-manifest.json", '{"." : "1.2.4"}')
        self.write("apps/desktop/package.json", '{"version":"1.2.4","dependencies":{"a":"1"}}')
        self.write("apps/desktop/package-lock.json", '{"version":"1.2.4","packages":{"":{"version":"1.2.4"},"node_modules/a":{"version":"1"}}}')
        self.commit()
        self.assertEqual(self.keys()[0], before[0])
        self.assertNotEqual(self.keys()[1], before[1])

    def test_dependency_changes_are_not_normalized(self):
        before = self.keys()
        self.write("apps/desktop/package-lock.json", '{"version":"1.2.3","packages":{"":{"version":"1.2.3"},"node_modules/a":{"version":"2"}}}')
        self.commit()
        self.assertNotEqual(self.keys()[0], before[0])

    def test_unsynchronized_version_fails_closed(self):
        self.write("apps/desktop/package.json", '{"version":"1.2.4"}')
        self.commit()
        with self.assertRaises(ValueError):
            self.keys()

    def test_packaging_change_invalidates_only_package(self):
        before = self.keys()
        self.write(".github/actions/package-linux/action.yml", "new packaging")
        self.commit()
        self.assertEqual(self.keys()[0], before[0])
        self.assertNotEqual(self.keys()[1], before[1])

    def test_unknown_files_are_inputs_not_silently_ignored(self):
        before = self.keys()
        self.write("unknown-config.yml", "x: 1")
        self.commit()
        self.assertNotEqual(self.keys()[0], before[0])

    def test_legacy_migration_only_relocates_exact_independent_steps(self):
        old = "native-before\n" + "".join(quality.LEGACY_MOVED_STEPS) + "native-after\n"
        new = "native-before\nnative-after\n"
        self.assertTrue(quality.relocated_gate(old, new))
        self.assertFalse(quality.relocated_gate(old, new + "changed native test\n"))
        self.assertFalse(quality.relocated_gate(old.replace("pipx install", "other install"), new))

    def test_local_cargo_versions_only(self):
        original = b'[[package]]\nname = "homerun-app"\nversion = "1.2.3"\n[[package]]\nname = "external"\nversion = "1.2.3"\nsource = "registry"\n'
        result = json.loads(quality.normalized_version("apps/desktop/src-tauri/Cargo.lock", original, "1.2.3"))
        self.assertEqual(result["package"][0]["version"], "0.0.0")
        self.assertEqual(result["package"][1]["version"], "1.2.3")


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        self.platform = "ubuntu-24.04"
        self.key = "a" * 64
        self.run = {
            "id": 123, "run_attempt": 2, "head_sha": "b" * 40,
            "status": "completed", "conclusion": "failure", "event": "pull_request",
            "path": ".github/workflows/ci.yml",
            "head_repository": {"full_name": quality.REPO}, "repository": {"full_name": quality.REPO},
        }
        self.receipt = {
            "schema": 2, "kind": "quality", "platform": self.platform, "fingerprint": self.key,
            "run_id": 123, "run_attempt": 1, "workflow_head": "b" * 40, "revision": "c" * 40,
            "version": "1.2.3", "tools": {"rustc": "test"},
        }

    def test_pr_merge_sha_and_run_head_can_differ(self):
        self.assertTrue(quality.trusted_run(self.run, self.platform))
        self.assertTrue(quality.matches(self.receipt, self.run, "quality", self.platform, self.key, "1.2.4"))

    def test_fork_and_other_workflow_are_rejected(self):
        for changes in ({"head_repository":{"full_name":"other/fork"}}, {"path":".github/workflows/other.yml"}):
            self.assertFalse(quality.trusted_run(dict(self.run, **changes), self.platform))

    def test_wrong_content_attempt_platform_or_toolchain_fails(self):
        for key, value in (("fingerprint", "wrong"), ("platform", "windows-2022"), ("run_attempt", 3), ("workflow_head", "d" * 40)):
            self.assertFalse(quality.matches(dict(self.receipt, **{key:value}), self.run, "quality", self.platform, self.key))
        self.assertFalse(quality.matches(self.receipt, self.run, "quality", self.platform, self.key, required_tools={"rustc":"new"}))

    def test_package_version_cannot_be_renamed(self):
        package = dict(self.receipt, kind="package")
        self.assertFalse(quality.matches(package, self.run, "package", self.platform, self.key, "1.2.4"))
        self.assertTrue(quality.matches(package, self.run, "package", self.platform, self.key, "1.2.3"))

    def test_live_matrix_can_supply_completed_platform_without_waiting_for_other_jobs(self):
        self.assertTrue(quality.trusted_run(dict(self.run, status="in_progress"), self.platform))

    def test_adopted_evidence_requires_its_own_verified_step(self):
        job = {"name":"Quality (Ubuntu x64)", "status":"completed", "conclusion":"success",
               "steps":[{"name":name,"conclusion":"success"} for name in
                        ("Adopt verified legacy quality evidence","Upload verified quality receipt")]}
        self.assertFalse(quality.verified_job([job], "quality", self.platform))
        self.assertTrue(quality.verified_job([job], "quality", self.platform, migrated=True))

    def test_artifact_overwrite_changes_identity(self):
        item = {"name":"package", "id":1, "digest":"sha256:" + self.key, "size_in_bytes":100, "expired":False}
        old = quality.artifact_identities([item], ["package"])
        self.assertNotEqual(old, quality.artifact_identities([dict(item, id=2)], ["package"]))
        self.assertIsNone(quality.artifact_identities([dict(item, expired=True)], ["package"]))

    def test_successful_quality_survives_later_packaging_failure(self):
        job = {"name":"Quality (Ubuntu x64)", "status":"completed", "conclusion":"failure",
               "steps":[{"name":name,"conclusion":"success"} for name in
                        ("Quality gates","Record verified quality evidence","Upload verified quality receipt")]}
        self.assertTrue(quality.verified_job([job], "quality", self.platform))
        self.assertFalse(quality.verified_job([job], "package", self.platform))
        job["steps"][0]["conclusion"] = "skipped"
        self.assertFalse(quality.verified_job([job], "quality", self.platform))


if __name__ == "__main__":
    unittest.main()
