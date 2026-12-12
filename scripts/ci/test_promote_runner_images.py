"""Offline regression fixtures for image promotion."""
import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "promotion", Path(__file__).with_name("promote-runner-images.py")
)
promotion = importlib.util.module_from_spec(spec)
spec.loader.exec_module(promotion)
BASE = "sha256:" + "a" * 64
RUST = "sha256:" + "b" * 64
OLD_BASE = "sha256:" + "c" * 64
OLD_RUST = "sha256:" + "d" * 64


class FakeRegistry:
    def __init__(self, tags=None, fail=None):
        self.tags = dict(tags or {})
        self.fail = fail
        self.writes = []

    def get(self, tag):
        return self.tags.get(tag)

    def put(self, tag, digest):
        self.writes.append((tag, digest))
        if self.fail == tag:
            self.fail = None
            raise RuntimeError("interrupted publication")
        self.tags[tag] = digest


class ImagePromotionTest(unittest.TestCase):
    def test_numeric_version_order_and_untrusted_shapes(self):
        self.assertEqual(promotion.newest(["v1.9.0", "v1.10.0", "v99", "v9.0.0-rc.1"]), "v1.10.0")
        self.assertIsNone(promotion.version("v01.0.0"))

    def test_retry_cannot_replace_version_identity(self):
        registry = FakeRegistry({"v1.2.3": OLD_BASE})
        with self.assertRaises(RuntimeError):
            promotion.immutable_pair(registry, "v1.2.3", BASE, RUST)
        self.assertEqual(registry.writes, [])

    def test_interrupted_version_pair_can_resume_without_replacing_base(self):
        registry = FakeRegistry(fail="rust-v1.2.3")
        with self.assertRaises(RuntimeError):
            promotion.immutable_pair(registry, "v1.2.3", BASE, RUST)
        self.assertEqual(registry.tags, {"v1.2.3": BASE})
        promotion.immutable_pair(registry, "v1.2.3", BASE, RUST)
        self.assertEqual(registry.tags["rust-v1.2.3"], RUST)
        self.assertEqual(registry.writes.count(("v1.2.3", BASE)), 1)

    def test_failed_second_alias_restores_previous_pair(self):
        registry = FakeRegistry({"ubuntu-24.04": OLD_BASE, "rust": OLD_RUST}, fail="rust")
        with self.assertRaises(RuntimeError):
            promotion.floating_pair(registry, BASE, RUST)
        self.assertEqual(registry.tags, {"ubuntu-24.04": OLD_BASE, "rust": OLD_RUST})

    def test_first_publication_interruption_is_repairable(self):
        registry = FakeRegistry(fail="rust")
        with self.assertRaises(RuntimeError):
            promotion.floating_pair(registry, BASE, RUST)
        promotion.floating_pair(registry, BASE, RUST)
        self.assertEqual(registry.tags, {"ubuntu-24.04": BASE, "rust": RUST})

    def test_pair_pointer_survives_interrupted_convenience_aliases(self):
        registry = FakeRegistry({"paired": OLD_RUST, "ubuntu-24.04": OLD_BASE, "rust": OLD_RUST}, fail="rust")
        promotion.publish_pair_pointer(registry, RUST)
        with self.assertRaises(RuntimeError):
            promotion.floating_pair(registry, BASE, RUST)
        self.assertEqual(registry.get("paired"), RUST)
        self.assertEqual(registry.get("rust"), OLD_RUST)
        promotion.publish_pair_pointer(registry, RUST)
        self.assertEqual(registry.writes.count(("paired", RUST)), 1)

    def test_failed_pointer_update_leaves_previous_pair(self):
        registry = FakeRegistry({"paired": OLD_RUST}, fail="paired")
        with self.assertRaises(RuntimeError):
            promotion.publish_pair_pointer(registry, RUST)
        self.assertEqual(registry.get("paired"), OLD_RUST)

    def test_pair_is_promoted_and_retry_is_idempotent(self):
        registry = FakeRegistry()
        promotion.floating_pair(registry, BASE, RUST)
        promotion.floating_pair(registry, BASE, RUST)
        self.assertEqual(registry.writes, [("ubuntu-24.04", BASE), ("rust", RUST)])


if __name__ == "__main__":
    unittest.main()
