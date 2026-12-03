#!/usr/bin/env python3
"""Local stage-contract tests; never start a role, engine or network request."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("ab.sh")


class Stages(unittest.TestCase):
    def shell(self, body):
        with tempfile.TemporaryDirectory() as root:
            result = subprocess.run(
                ["bash", "-eu", "-c", 'source "$1"; ROOT=$2; EVIDENCE=$2/results; '
                 'mkdir -p "$EVIDENCE"; ' + body, "bash", str(SCRIPT), root],
                text=True, capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            return result.stdout

    def test_fixture_is_pinned_and_adopt_requires_lmcache(self):
        out = self.shell('MODEL_REPO=Qwen/Qwen3-0.6B; MODEL_REV=$(printf "%040d" 1); '
                         'MODEL_PATH="$ROOT/model"; mkdir -p "$MODEL_PATH"; '
                         'ab_fixture rental-adopt restart_only rental-sglang-adopt required; '
                         'cat "$ROOT/deployments/rental-adopt.json"')
        doc = json.loads(out)
        self.assertEqual(doc["engine"], "rental-sglang-adopt")
        self.assertEqual(doc["residency"], "restart_only")
        self.assertEqual(doc["lmcache"], "required")
        self.assertEqual(doc["lmcache_pool"], "4GiB")
        self.assertTrue(doc["model"].endswith("/model"))

    def test_both_failed_old_starts_precede_reapply(self):
        out = self.shell(r'''
OLD_BIN=old
role_up() { :; }
role_down() { :; }
ab_reboot_barrier() { :; }
ab_reboot_guard() { :; }
capture() {
  printf '%s\n' "$1"
  case "$1" in
    a-old-first-start|a-old-second-start) return 7 ;;
    a-old-before-reapply) printf '{"revision":"2"}' > "$EVIDENCE/$1.out" ;;
  esac
}
evidence() { :; }
ready() { :; }
chat() { :; }
record() { :; }
stage_a_old_after
''')
        labels = out.splitlines()
        self.assertLess(labels.index("a-old-first-start"), labels.index("a-old-second-start"))
        self.assertLess(labels.index("a-old-second-start"), labels.index("a-old-reapply"))
        self.assertIn("a-old-reapplied-start", labels)

    def test_new_first_failure_invalidates_stage(self):
        self.shell(r'''
NEW_BIN=new
role_up() { :; }
ab_reboot_barrier() { :; }
ab_reboot_guard() { :; }
capture() { return 7; }
ready() { echo 'unexpected ready'; return 1; }
record() { echo 'unexpected pass'; return 1; }
if stage_a_new_after; then exit 1; fi
''')

    def test_adopt_after_never_deploys(self):
        out = self.shell(r'''
NEW_BIN=new
role_up() { :; }
role_down() { :; }
capture() { printf '%s\n' "$*"; }
ready() { :; }
evidence() { :; }
chat() { :; }
record() { :; }
stage_a_adopt_after
''')
        self.assertIn("start deployment rental-adopt --wait", out)
        self.assertNotIn("deploy model", out)

    def test_b_enables_parking_without_changing_a_profile(self):
        out = self.shell(r'''
RELEASE_BIN=new RELEASE_VERSION=0.2.1 SG_ENV="$ROOT/env"
ab_preflight() { :; }
ab_backup() { :; }
role_up() { :; }
role_down() { :; }
capture() { printf '%s\n' "$*"; }
ab_fixture() { printf 'fixture %s\n' "$*"; }
ab_start() { :; }
ab_stop() { :; }
ab_park() { :; }
chat() { :; }
evidence() { :; }
record() { :; }
stage_b
''')
        self.assertIn("--name rental-sglang-b --deep-park enabled", out)
        self.assertIn("fixture rental-b deep rental-sglang-b", out)
        self.assertLess(out.index("b-engine-add"), out.index("fixture rental-b"))


if __name__ == "__main__":
    unittest.main()
