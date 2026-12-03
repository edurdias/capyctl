#!/usr/bin/env python3
"""CPU checks for rental preparation only; these do not qualify an engine."""
import json
import os
from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).with_name("cd.sh")
DESCRIPTION = SCRIPT.with_name("install-description.json")


class RentalCDTests(unittest.TestCase):
    def shell(self, command, root):
        env = os.environ.copy()
        env.update(SESSION_ROOT=str(root), ROOT=str(root), EVIDENCE=str(root / "results"),
                   SESSION_PYTHON=sys.executable, CUDA_HOME=str(root / "cuda"))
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
            self.assertEqual(env["CUDA_HOME"], str(root / "cuda"))

    def test_userns_command_has_no_sudo_and_preserves_private_environment(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            result = self.shell('''
export CD_C_PATH=userns CD_C_UID=1001 CD_C_GID=1001 CD_C_GROUPS=1001,1002
export CD_C_HOST_NETNS='net:[host]' LD_LIBRARY_PATH="$SESSION_ROOT/cuda/lib64"
export HF_TOKEN=secret BASH_ENV=/not/carried LD_PRELOAD=
unshare() { "$SESSION_PYTHON" -c 'import json,sys; print(json.dumps(sys.argv[1:]))' "$@"; }
cd_c_namespace_exec bash "$SESSION_ROOT/runner" probe
''', root)
            self.assertEqual(result.returncode, 0, result.stderr)
            argv = json.loads(result.stdout)
            self.assertEqual(argv[:5], ["--user", "--map-current-user", "--net", "bash", "-c"])
            self.assertIn('ip link set lo up; exec "$@"', argv[5])
            self.assertEqual(argv[7:9], ["env", "-i"])
            self.assertIn(f"CUDA_HOME={root}/cuda", argv)
            self.assertIn(f"LD_LIBRARY_PATH={root}/cuda/lib64", argv)
            self.assertIn(f"SESSION_PYTHON={sys.executable}", argv)
            self.assertFalse(any(arg.startswith(("HF_TOKEN=", "BASH_ENV=", "LD_PRELOAD=")) for arg in argv))
            self.assertNotIn("sudo", argv)

    def test_sudo_fallback_drops_ids_and_groups_before_clean_environment_and_trace(self):
        for choice in ("sudo-setpriv", "sudo-user"):
            with self.subTest(choice=choice), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                result = self.shell('''
export CD_C_PATH=''' + choice + ''' CD_C_UID=1001 CD_C_GID=1002 CD_C_GROUPS=1002,1003
export CD_C_HOST_NETNS='net:[host]' LD_LIBRARY_PATH="$SESSION_ROOT/cuda/lib64"
sudo() { "$SESSION_PYTHON" -c 'import json,sys; print(json.dumps(sys.argv[1:]))' "$@"; }
cd_c_namespace_exec bash "$SESSION_ROOT/runner" trace sglang off "$SESSION_ROOT/runner"
''', root)
                self.assertEqual(result.returncode, 0, result.stderr)
                argv = json.loads(result.stdout)
                self.assertEqual(argv[:6], ["-n", "--", "unshare", "--net", "bash", "-c"])
                self.assertIn('ip link set lo up; exec "$@"', argv[6])
                self.assertNotIn("--user", argv)
                if choice == "sudo-setpriv":
                    self.assertEqual(argv[8:15], ["setpriv", "--reuid", "1001", "--regid", "1002", "--groups", "1002,1003"])
                    offset = 15
                else:
                    self.assertEqual(argv[8:15], ["sudo", "-n", "-u", "#1001", "-g", "#1002", "--"])
                    offset = 15
                self.assertEqual(argv[offset:offset + 2], ["env", "-i"])
                self.assertIn(f"CUDA_HOME={root}/cuda", argv)
                self.assertIn(f"LD_LIBRARY_PATH={root}/cuda/lib64", argv)
                self.assertEqual(argv[-6:], ["bash", str(root / "runner"), "trace", "sglang", "off", str(root / "runner")])
                # strace is launched only by the already-dropped runner.
                self.assertNotIn("strace", argv)

    def test_namespace_selection_probes_userns_before_each_sudo_drop_choice(self):
        for userns_ok, setpriv in ((True, True), (False, True), (False, False)):
            with self.subTest(userns_ok=userns_ok, setpriv=setpriv), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                result = self.shell('''
id() { case $1 in -u|-g) echo 1001 ;; -G) echo '1001 1002' ;; esac; }
readlink() { echo 'net:[host]'; }
command() {
    if [[ $1 == -v && $2 == setpriv ]]; then return ''' + ("0" if setpriv else "1") + '''; fi
    if [[ $1 == -v && $2 == sudo ]]; then return 0; fi
    builtin command "$@"
}
cd_capture() { shift; "$@"; }
cd_c_namespace_exec() {
    printf '%s\\n' "$CD_C_PATH"
    [[ $CD_C_PATH != userns || ''' + ("1" if userns_ok else "0") + ''' == 1 ]]
}
cd_c_select_namespace "$ROOT/runner"
printf 'selected=%s groups=%s\\n' "$CD_C_PATH" "$CD_C_GROUPS"
''', root)
                self.assertEqual(result.returncode, 0, result.stderr)
                choice = "userns" if userns_ok else ("sudo-setpriv" if setpriv else "sudo-user")
                expected = ["userns"] + ([] if userns_ok else [choice])
                self.assertEqual(result.stdout.splitlines(), expected + [f"selected={choice} groups=1001,1002"])

    def test_all_embedded_python_helpers_compile(self):
        for index, fragment in enumerate(SCRIPT.read_text().split("<<'PY'")[1:]):
            with self.subTest(helper=index):
                compile(fragment.split("\n", 1)[1].split("\nPY", 1)[0], str(SCRIPT), "exec")

    def test_guardian_journals_its_actual_process_identity_before_readiness(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            manifest = root / "namespace.json"
            manifest.write_text(json.dumps({"members": [{"pid": 42, "start": "123"}]}))
            code = SCRIPT.read_text().split('setsid "$SESSION_PYTHON"', 1)[1].split("\n", 1)[1].split("\nPY", 1)[0]
            original_read = Path.read_text
            def read_text(path, *args, **kwargs):
                if str(path) == "/proc/43/stat":
                    return "43 (python) " + " ".join(["0"] * 19 + ["456"])
                return original_read(path, *args, **kwargs)
            with patch.object(sys, "argv", ["guardian", str(manifest)]), \
                 patch("os.getpid", return_value=43), patch.object(Path, "read_text", read_text), \
                 patch("signal.alarm") as alarm, patch("signal.pause", side_effect=KeyboardInterrupt):
                with self.assertRaises(KeyboardInterrupt):
                    exec(compile(code, str(SCRIPT), "exec"), {})
            alarm.assert_called_once_with(4 * 60 * 60)
            self.assertTrue((root / "guardian.ready").exists())
            self.assertEqual(json.loads(manifest.read_text())["members"],
                             [{"pid": 42, "start": "123"}, {"pid": 43, "start": "456"}])

    def embedded_python(self, function):
        return SCRIPT.read_text().split(function + "() {", 1)[1].split("<<'PY'\n", 1)[1].split("\nPY", 1)[0]

    def test_inside_verification_rejects_wrong_uid_groups_or_host_namespace(self):
        code = self.embedded_python("cd_c_verify")
        env = {"CD_C_UID": "1001", "CD_C_GID": "1002", "CD_C_GROUPS": "1002,1003",
               "CD_C_HOST_NETNS": "net:[host]", "CD_C_PATH": "sudo-setpriv"}
        for uid, groups, netns, good in ((1001, [1002, 1003], "net:[private]", True),
                                         (0, [1002, 1003], "net:[private]", False),
                                         (1001, [1002], "net:[private]", False),
                                         (1001, [1002, 1003], "net:[host]", False)):
            with self.subTest(uid=uid, groups=groups, netns=netns), \
                 patch.dict(os.environ, env), patch("os.getuid", return_value=uid), \
                 patch("os.geteuid", return_value=uid), patch("os.getgid", return_value=1002), \
                 patch("os.getegid", return_value=1002), patch("os.getgroups", return_value=groups), \
                 patch("os.readlink", return_value=netns):
                if good:
                    exec(compile(code, str(SCRIPT), "exec"), {})
                else:
                    with self.assertRaises(AssertionError):
                        exec(compile(code, str(SCRIPT), "exec"), {})

    def test_strict_missing_bwrap_and_apparmor_policy_does_not_gate_standard(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            feature = root / "bin" / "install-feature"
            feature.mkdir(parents=True)
            (feature / "source-commit").write_text("b29a0f402d09b851c0d0f6d7a2f23ceacfefbf46\n")
            result = self.shell('''
export INSTALL_BIN=/bin/true SG_ENV="$SESSION_ROOT/managed-env"
record() { printf '%s\\t%s\\t%s\\t%s\\n' "$@"; }
cd_d_bwrap_available() { return 1; }
cd_d_userns_policy() { echo 1; }
manifest_namespace() { :; }
cd_capture() { [[ $1 != d-user-namespaces ]]; }
role_down() { :; }
role_up() { echo standard-installation-continues; exit 0; }
stage_d
''', root)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("strict-namespaces\tblocked", result.stdout)
            self.assertIn("strict-sandbox\tblocked", result.stdout)
            self.assertIn("apparmor_restrict_unprivileged_userns=1", result.stdout)
            self.assertIn("standard-installation-continues", result.stdout)
            self.assertFalse((root / "d" / "sandbox-probe").exists())

    def test_cleanup_uses_guardian_after_tracer_exit_and_ignores_root_supervisor(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            arm = root / "c" / "sglang-off"
            arm.mkdir(parents=True)
            manifest = {"boot": "boot", "netns": "net:[private]", "uid": 1001,
                        "members": [{"pid": 42, "start": "123"}, {"pid": 43, "start": "123"}]}
            (arm / "namespace.json").write_text(json.dumps(manifest))
            original_read = Path.read_text
            original_stat = os.stat
            live = {43, 44}
            def read_text(path, *args, **kwargs):
                if str(path) == "/proc/sys/kernel/random/boot_id":
                    return "boot"
                if str(path) in ("/proc/43/stat", "/proc/44/stat"):
                    return str(path).split('/')[2] + " (python) " + " ".join(["0"] * 19 + ["123"])
                return original_read(path, *args, **kwargs)
            def kill(pid, sig):
                self.assertIn(pid, (43, 44))
                live.discard(pid)
            with patch.object(sys, "argv", ["cleanup", str(root / "c")]), \
                 patch("os.getuid", return_value=1001), patch.object(Path, "read_text", read_text), \
                 patch("glob.glob", side_effect=lambda _: ["/proc/1/ns/net"] + [f"/proc/{pid}/ns/net" for pid in live]), \
                 patch("os.stat", side_effect=lambda path, *args, **kwargs: SimpleNamespace(st_uid=0 if str(path) == "/proc/1" else 1001) if str(path) in ("/proc/1", "/proc/43", "/proc/44") else original_stat(path, *args, **kwargs)), \
                 patch("os.readlink", return_value="net:[private]"), patch("os.kill", side_effect=kill):
                with self.assertRaises(SystemExit) as result:
                    exec(compile(self.embedded_python("cleanup_c"), str(SCRIPT), "exec"), {})
                self.assertEqual(result.exception.code, 0)
            self.assertEqual(json.loads((arm / "cleanup.json").read_text()), {"removed": True, "remaining_pids": []})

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
