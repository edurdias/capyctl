"""Local transport preserves the runner protocol without requiring sshd."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


HERE = Path(__file__).parent


def run(*args):
    return subprocess.run(
        ["bash", str(HERE / "run.sh"), *args],
        capture_output=True, text=True, check=False,
    )


class LocalTransportTests(unittest.TestCase):
    def test_local_dry_run(self):
        result = run("--local", "--dry-run", "--only", "LC13")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("LC13", result.stdout)

    def test_local_transport_is_exclusive(self):
        for transport in [("--ssh", "localhost"), ("--host", "a"), ("--host", "b")]:
            for local_first in [True, False]:
                with self.subTest(transport=transport, local_first=local_first):
                    args = ("--local", *transport) if local_first else (*transport, "--local")
                    result = run(*args, "--dry-run")
                    self.assertEqual(result.returncode, 2)
                    self.assertIn("usage:", result.stderr)

    def test_lab_safety_stays_enforced(self):
        result = run("--host", "a", "--dry-run")
        self.assertEqual(result.returncode, 2)
        self.assertIn("existing environments are read-only", result.stderr)
        result = run("--host", "b", "--dry-run")
        self.assertEqual(result.returncode, 2)
        self.assertIn("requires current owner release", result.stderr)

    def test_local_helpers_copy_and_execute(self):
        source = (HERE / "run.sh").read_text()
        helpers = source[source.index("remote() {"):source.index('mkdir -p "$OUT"')]
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "home with spaces"
            home.mkdir()
            (home / "source file").write_text("local transport\n")
            (home / "export").mkdir()
            (home / "export" / "row").write_text("evidence\n")
            (home / "collected").mkdir()
            script = 'set -euo pipefail\nLOCAL=1\n' + helpers + '''
remote 'test "$HOME" = "$EXPECTED_HOME"'
copy "$HOME/source file" ':destination file'
remote 'cmp "$HOME/source file" "$HOME/destination file"'
copy -rltz ':export/' "$HOME/collected/"
if remote 'exit 7'; then exit 1; else test "$?" = 7; fi
'''
            result = subprocess.run(
                ["bash", "-c", script], capture_output=True, text=True, check=False,
                env={**os.environ, "HOME": str(home), "EXPECTED_HOME": str(home)},
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((home / "destination file").read_text(), "local transport\n")
            self.assertEqual((home / "collected" / "row").read_text(), "evidence\n")


if __name__ == "__main__":
    unittest.main()
