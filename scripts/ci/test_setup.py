"""Exercise setup without installing dependencies or modifying real user settings."""
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "POSIX shell fixture")
class SetupTest(unittest.TestCase):
    def run_setup(self, config=None, node_supported=True):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            home = root / "home"
            home.mkdir()
            config_path = home / ".config" / "homerun" / "config.toml"
            if config is not None:
                config_path.parent.mkdir(parents=True)
                config_path.write_bytes(config)
                config_path.chmod(0o600)
            commands = root / "bin"
            commands.mkdir()
            calls = root / "calls"
            work = root / "work"
            (work / "apps" / "desktop").mkdir(parents=True)
            fixtures = {
                "rustc": "echo 'rustc 1.99.0'",
                "cargo": 'printf "cargo %s\\n" "$*" >> "$CALLS"',
                "npm": 'printf "npm %s\\n" "$*" >> "$CALLS"',
                "node": (
                    'if [ "$1" = "--version" ]; then echo v24.0.0; '
                    f'else exit {0 if node_supported else 1}; fi'
                ),
                "uname": "echo Linux",
                "xcode-select": "exit 99",
            }
            for name, body in fixtures.items():
                target = commands / name
                target.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
                target.chmod(0o755)
            env = dict(os.environ, HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"),
                       PATH=str(commands) + os.pathsep + os.environ["PATH"], CALLS=str(calls))
            result = subprocess.run(
                ["bash", str(ROOT / "scripts" / "setup.sh")],
                cwd=work, env=env, text=True, capture_output=True, timeout=15, check=False,
            )
            if node_supported:
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(calls.read_text().splitlines(), [
                    "cargo build --locked --release -p homerund -p homerun",
                    "npm ci",
                ])
            else:
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Node.js 24", result.stdout)
                self.assertFalse(calls.exists())
            if config is None:
                self.assertEqual(list(home.rglob("*")), [])
            else:
                self.assertEqual(config_path.read_bytes(), config)
                self.assertEqual(config_path.stat().st_mode & 0o777, 0o600)

    def test_fresh_home_leaves_schema_initialization_to_daemon(self):
        self.run_setup()

    def test_existing_settings_and_permissions_are_preserved(self):
        self.run_setup(b'base_dir = "/custom/location"\n')

    def test_unsupported_node_fails_before_build_or_install(self):
        self.run_setup(node_supported=False)


if __name__ == "__main__":
    unittest.main()
