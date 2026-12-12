"""Regression guard for immutable external workflow/action references."""
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
USES = re.compile(r"^\s*(?:-\s*)?uses:\s*['\"]?([^'\"\s#]+)", re.MULTILINE)
PIN = re.compile(r"[^@\s]+@[0-9a-f]{40}\Z")


def mutable_references(source):
    return [
        ref
        for ref in USES.findall(source)
        if not ref.startswith("./") and not PIN.fullmatch(ref)
    ]


class ActionPinsTest(unittest.TestCase):
    def test_moving_tags_branches_and_container_tags_are_rejected(self):
        self.assertEqual(
            mutable_references(
                "  - uses: actions/checkout@v6\n"
                "    uses: 'owner/action@main'\n"
                "    uses: docker://alpine:latest\n"
            ),
            ["actions/checkout@v6", "owner/action@main", "docker://alpine:latest"],
        )

    def test_local_and_commit_pinned_references_are_allowed(self):
        self.assertEqual(
            mutable_references(
                "  - uses: ./.github/actions/setup-build\n"
                "  - uses: owner/action@" + "a" * 40 + " # v1\n"
            ),
            [],
        )

    def test_repository_workflows_and_composites(self):
        paths = sorted(
            path
            for folder in (ROOT / ".github/workflows", ROOT / ".github/actions")
            for path in folder.rglob("*")
            if path.suffix in {".yaml", ".yml"}
        )
        self.assertTrue(paths, "no workflow or action files found")
        for path in paths:
            with self.subTest(path=path.relative_to(ROOT)):
                self.assertEqual(mutable_references(path.read_text(encoding="utf-8")), [])


if __name__ == "__main__":
    unittest.main()
