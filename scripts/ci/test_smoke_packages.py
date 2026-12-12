import importlib.util
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("smoke", Path(__file__).with_name("smoke-packages.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)


class PackageSmokeTest(unittest.TestCase):
    def test_rejects_archive_traversal(self):
        for name in ("../outside", "/absolute", "C:/absolute", "x/../../outside", "x\\..\\..\\outside"):
            self.assertFalse(smoke.safe_name(name), name)
        self.assertTrue(smoke.safe_name("./homerund"))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "bad.zip"
            with zipfile.ZipFile(archive, "w") as target:
                target.writestr("../escaped", "bad")
            with self.assertRaises(RuntimeError):
                smoke.extract_zip(archive, root / "dest")
            self.assertFalse((root / "escaped").exists())

    def test_missing_resource_is_not_ignored(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            notifications = root / "resources/notifications"
            notifications.mkdir(parents=True)
            for name in smoke.RESOURCES[:-1]:
                (notifications / name).write_bytes(b"fixture")
            with self.assertRaises(RuntimeError):
                smoke.check_resources(root)
            (notifications / smoke.RESOURCES[-1]).write_bytes(b"fixture")
            smoke.check_resources(root)

    def test_gui_requires_readiness_marker_not_only_exit_code(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "gui"
            binary.touch()
            with patch.object(smoke.subprocess, "run"):
                with self.assertRaises(RuntimeError):
                    smoke.check_gui(binary, "1.2.3", root)
            def ready(args, **kwargs):
                Path(args[-1]).write_text("1.2.3", encoding="utf-8")
            with patch.object(smoke.subprocess, "run", side_effect=ready):
                smoke.check_gui(binary, "1.2.3", root)

    def test_daemon_startup_requires_native_ipc_confirmation(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "homerund"
            binary.touch()
            with patch.object(smoke, "run", return_value="homerund 1.2.3"):
                with self.assertRaises(RuntimeError):
                    smoke.check_daemon_startup(binary, "1.2.3", root)
            with patch.object(smoke, "run", return_value="HomeRun package smoke passed: 1.2.3"):
                smoke.check_daemon_startup(binary, "1.2.3", root)

    def test_packaged_version_must_match(self):
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "homerund"
            binary.write_bytes(b"fixture")
            with patch.object(smoke, "run", return_value="homerund 1.2.3"):
                smoke.check_version(binary, "1.2.3")
                with self.assertRaises(RuntimeError):
                    smoke.check_version(binary, "1.2.4")


if __name__ == "__main__":
    unittest.main()
