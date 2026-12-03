#!/usr/bin/env python3
"""CPU checks for rental preparation only; these do not qualify an engine."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("cd.sh")
DESCRIPTION = SCRIPT.with_name("install-description.json")


class RentalCDTests(unittest.TestCase):
    def shell(self, command, root):
        env = os.environ.copy()
        env.update(SESSION_ROOT=str(root), ROOT=str(root), EVIDENCE=str(root / "results"))
        return subprocess.run(
            ["bash", "-c", 'set -Eeuo pipefail; source "$1"; ' + command, "test", str(SCRIPT)],
            env=env, text=True, capture_output=True, timeout=10,
        )

    def test_shell_syntax(self):
        result = subprocess.run(["bash", "-n", str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_description_pins_supported_engine_and_interpreter(self):
        spec = json.loads(DESCRIPTION.read_text())
        self.assertEqual(spec["package"], {"name": "sglang", "version": "0.5.21", "index": "primary"})
        self.assertEqual(spec["python"]["version"], "3.12.12")
        self.assertEqual(spec["platform"], {"os": "linux", "arch": "x86_64"})
        self.assertEqual(spec["install"]["mode"], "standard")
        self.assertNotIn("source", spec)
        self.assertNotIn("lock", spec)

    def test_scoped_home_and_caches_are_confined(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            result = self.shell('cd_scope "$SESSION_ROOT/d"; env', root)
            self.assertEqual(result.returncode, 0, result.stderr)
            env = dict(line.split("=", 1) for line in result.stdout.splitlines() if "=" in line)
            for key in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "HF_HOME", "TORCH_HOME", "TRITON_CACHE_DIR", "CUDA_CACHE_PATH", "TMPDIR", "UV_CACHE_DIR"):
                self.assertTrue(Path(env[key]).is_relative_to(root / "d"), key)
            self.assertEqual((root / "d" / "home" / "run").stat().st_mode & 0o777, 0o700)

    def test_json_reads_retained_preview_and_job_fields(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for value in ({"operation_id": "retained", "digest": "a" * 64}, {"result": {"operation_id": "retained", "digest": "a" * 64}}):
                (root / "preview.json").write_text(json.dumps(value))
                result = self.shell('cd_json "$ROOT/preview.json" operation_id; cd_json "$ROOT/preview.json" digest', root)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines(), ["retained", "a" * 64])

    def test_cleanup_previous_boot_is_idempotent_without_host_mutation(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            arm = root / "c" / "sglang-off"
            arm.mkdir(parents=True)
            (arm / "namespace.json").write_text(json.dumps({"boot": "test-previous-boot", "netns": "net:[0]", "uid": os.getuid()}))
            result = self.shell('cleanup_c; cleanup_c', root)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads((arm / "cleanup.json").read_text()), {"removed": True, "reason": "previous_boot"})

    def test_observational_arm_failures_do_not_gate_other_arms(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "results").mkdir()
            # Fail before namespace creation. No engine or network action occurs.
            result = self.shell('''
record() { printf '%s\\t%s\\t%s\\t%s\\n' "$@" >>"$EVIDENCE/rows"; }
capture() { return 37; }
ensure_vllm_environment() { :; }
manifest_namespace() { :; }
command() { if [[ ${1:-} == -v ]]; then return 0; else builtin command "$@"; fi; }
stage_c
''', root)
            self.assertEqual(result.returncode, 0, result.stderr)
            rows = [line.split("\t") for line in (root / "results" / "rows").read_text().splitlines()]
            blocked = [row for row in rows if row[2] == "blocked"]
            self.assertEqual([row[1] for row in blocked], ["sglang-off", "sglang-on", "vllm-off", "vllm-on"])
            self.assertFalse(any(row[2] == "observed" and "Ready/chat succeeded" in row[3] for row in rows))

    def test_capture_records_argv_and_preserves_real_failure_status(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "results").mkdir()
            result = self.shell('''
capture() { shift; "$@"; }
rc=0
cd_capture example bash -c 'exit 7' || rc=$?
printf '%s\\n' "$rc"
''', root)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), "7")
            log = (root / "results" / "cd-commands.sh").read_text()
            self.assertTrue(log.startswith("# example\nbash -c "))
            self.assertIn("exit", log)

    def test_cleanup_absent_namespace_retains_manifest_and_is_idempotent(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            arm = root / "c" / "vllm-on"
            arm.mkdir(parents=True)
            boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
            (arm / "namespace.json").write_text(json.dumps({"boot": boot, "netns": "net:[0]", "members": []}))
            result = self.shell('cleanup_c; cleanup_c', root)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(json.loads((arm / "cleanup.json").read_text())["removed"])
            self.assertTrue((arm / "namespace.json").exists())


if __name__ == "__main__":
    unittest.main()
