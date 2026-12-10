"""CPU-only artifact integrity tests; not native engine qualification."""
import hashlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import release_pins


class ReleasePinsTests(unittest.TestCase):
    # T45 / ADR0034: no test-only dependency bypass survives the owner decision.
    def test_lmcache_accepts_only_permitted_stable_pairs(self):
        for engine, version in (("vllm", "0.33.0"), ("sglang", "0.5.23"), ("sglang", "1.0.0")):
            with self.subTest(engine=engine, version=version):
                release_pins.validate_lmcache_packages({engine: version, "LMCache": "0.5.8"})
        for engine, version in (("vllm", "0.34.0"), ("vllm", "0.35.0"),
                                ("sglang", "0.5.23"), ("sglang", "1.0.0")):
            with self.subTest(engine=engine, version=version, lmcache="0.6.0rc1"):
                release_pins.validate_lmcache_packages({engine: version, "LMCache": "0.6.0rc1"})

    def test_lmcache_refuses_stable_vllm_even_with_old_override_versions(self):
        with self.assertRaisesRegex(ValueError, "November 12.*superseded"):
            release_pins.validate_lmcache_packages({
                "vllm": "0.34.0", "lmcache": "0.5.8", "opentelemetry-api": "1.45.1"})
        for packages in ({"vllm": "0.33.0", "lmcache": "0.5.7"},
                         {"vllm": "0.33.0", "lmcache": "0.6.0rc1"},
                         {"sglang": "0.5.22", "lmcache": "0.5.8"},
                         {"sglang": "0.5.22", "lmcache": "0.6.0rc1"}):
            with self.subTest(packages=packages), self.assertRaises(ValueError):
                release_pins.validate_lmcache_packages(packages)

    def response(self, content):
        response = io.BytesIO(content)
        response.status = 200
        return response

    @patch.object(release_pins.os, "killpg")
    @patch.object(release_pins.subprocess, "Popen")
    @patch.object(release_pins.subprocess, "run")
    @patch.object(release_pins.urllib.request, "build_opener")
    def test_mp_smoke_records_import_metrics_and_stops_owned_process(
            self, opener, run, popen, killpg):
        process = popen.return_value
        process.pid, process.returncode = 123, 0
        process.poll.return_value = None
        metrics = (b'# TYPE target_info gauge\ntarget_info{service_name="lmcache"} 1\n'
                   b"# TYPE lmcache_mp_event_bus_dropped_events_total counter\n"
                   b"lmcache_mp_event_bus_dropped_events_total 0\n")
        opener.return_value.open.side_effect = [
            self.response(b'{"is_healthy":true}'), self.response(metrics)]
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            release_pins.verify_lmcache_startup(Path("/test-only-env"), evidence, "CACHE")
            receipt = json.loads((evidence / "CACHE.startup.json").read_text())
            self.assertTrue(receipt["import_lmcache"])
            self.assertTrue(receipt["mp_startup"])
            self.assertTrue(receipt["metrics"])
            self.assertTrue(receipt["process_stopped"])
            self.assertFalse(receipt["qualified"])
            self.assertEqual(receipt["native_metric_names"],
                             ["lmcache_mp_event_bus_dropped_events_total"])
            self.assertFalse(receipt["row_metrics_verified"])
            self.assertEqual(receipt["required_row_counter_families"],
                             ["lookup_hit_tokens", "lookup_requested_tokens", "num_chunks_loaded"])
            self.assertEqual((evidence / "CACHE.startup.metrics.txt").read_bytes(), metrics)
        self.assertEqual(run.call_args.kwargs["timeout"], 30)
        command = popen.call_args.args[0]
        self.assertEqual(command[0], "/test-only-env/bin/lmcache")
        self.assertEqual(command[command.index("--transport") + 1], "zmq")
        self.assertIn("engine_driven", command)
        self.assertIn("--no-l1-use-lazy", command)
        self.assertEqual(command[command.index("--host") + 1], "127.0.0.1")
        self.assertEqual(command[command.index("--http-host") + 1], "127.0.0.1")
        self.assertTrue(popen.call_args.kwargs["start_new_session"])
        self.assertEqual(popen.call_args.kwargs["env"]["LMCACHE_TRACK_USAGE"], "false")
        killpg.assert_called_once_with(123, release_pins.signal.SIGTERM)
        process.wait.assert_called_once_with(timeout=10)

    @patch.object(release_pins.os, "killpg")
    @patch.object(release_pins.subprocess, "Popen")
    @patch.object(release_pins.subprocess, "run")
    def test_mp_smoke_starts_a_06_server_over_grpc(self, run, popen, killpg):
        run.return_value.stdout = "0.6.0rc1\n"
        popen.return_value.poll.return_value = 2
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaises(RuntimeError):
                release_pins.verify_lmcache_startup(
                    Path("/test-only-env"), Path(directory), "CACHE")
        command = popen.call_args.args[0]
        self.assertEqual(command[command.index("--transport") + 1], "grpc")

    @patch.object(release_pins.os, "killpg")
    @patch.object(release_pins.subprocess, "Popen")
    @patch.object(release_pins.subprocess, "run")
    def test_mp_smoke_exit_fails_instead_of_qualifying(self, run, popen, killpg):
        process = popen.return_value
        process.pid, process.returncode = 123, 1
        process.poll.return_value = 1
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            with self.assertRaisesRegex(RuntimeError, "process exited"):
                release_pins.verify_lmcache_startup(Path("/test-only-env"), evidence, "CACHE")
            receipt = json.loads((evidence / "CACHE.startup.json").read_text())
            self.assertTrue(receipt["import_lmcache"])
            self.assertFalse(receipt["mp_startup"])
            self.assertFalse(receipt["metrics"])
            self.assertFalse((evidence / "CACHE.startup.metrics.txt").exists())
        killpg.assert_called_once()

    @patch.object(release_pins.os, "killpg")
    @patch.object(release_pins.subprocess, "Popen")
    @patch.object(release_pins.subprocess, "run")
    @patch.object(release_pins.time, "monotonic", side_effect=[0, 0, 91, 92])
    def test_mp_smoke_deadline_kills_unresponsive_server(self, clock, run, popen, killpg):
        process = popen.return_value
        process.pid, process.returncode = 123, -9
        process.wait.side_effect = [release_pins.subprocess.TimeoutExpired("lmcache", 10), -9]
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(TimeoutError, "exceeded 90 seconds"):
                release_pins.verify_lmcache_startup(Path("/test-only-env"), Path(directory), "CACHE")
            receipt = json.loads((Path(directory) / "CACHE.startup.json").read_text())
            self.assertFalse(receipt["mp_startup"])
            self.assertTrue(receipt["process_stopped"])
        self.assertEqual([call.args[1] for call in killpg.call_args_list],
                         [release_pins.signal.SIGTERM, release_pins.signal.SIGKILL])
        self.assertEqual([call.kwargs["timeout"] for call in process.wait.call_args_list], [10, 5])

    @patch.object(release_pins.subprocess, "Popen")
    @patch.object(release_pins.subprocess, "run",
                  side_effect=release_pins.subprocess.CalledProcessError(1, "import lmcache"))
    def test_import_failure_never_starts_mp_server(self, run, popen):
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            with self.assertRaises(release_pins.subprocess.CalledProcessError):
                release_pins.verify_lmcache_startup(Path("/test-only-env"), evidence, "CACHE")
            receipt = json.loads((evidence / "CACHE.startup.json").read_text())
            self.assertFalse(receipt["import_lmcache"])
            self.assertFalse(receipt["mp_startup"])
        popen.assert_not_called()

    @patch.object(release_pins.os, "killpg")
    @patch.object(release_pins.subprocess, "Popen")
    @patch.object(release_pins.subprocess, "run")
    @patch.object(release_pins.urllib.request, "build_opener")
    @patch.object(release_pins.time, "sleep")
    @patch.object(release_pins.time, "monotonic", side_effect=[0, 0, 1, 91, 92])
    def test_target_info_and_python_metrics_do_not_prove_native_metrics(
            self, clock, sleep, opener, run, popen, killpg):
        process = popen.return_value
        process.pid, process.returncode = 123, 0
        process.poll.return_value = None
        opener.return_value.open.side_effect = [
            self.response(b'{"is_healthy":true}'),
            self.response(b"# TYPE python_gc_objects_collected_total counter\n"
                          b"python_gc_objects_collected_total 1\n"
                          b"# TYPE target_info gauge\ntarget_info 1\n")]
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            with self.assertRaisesRegex(TimeoutError, "exceeded 90 seconds"):
                release_pins.verify_lmcache_startup(Path("/test-only-env"), evidence, "CACHE")
            receipt = json.loads((evidence / "CACHE.startup.json").read_text())
            self.assertFalse(receipt["metrics"])
            self.assertFalse((evidence / "CACHE.startup.metrics.txt").exists())

    def test_architecture_selection_and_provenance(self):
        for arch, alias in (("x86_64", "amd64"), ("aarch64", "arm64")):
            pin = release_pins.vllm_wheel(arch)
            self.assertEqual(pin, release_pins.vllm_wheel(alias))
            self.assertTrue(pin.url.startswith("https://files.pythonhosted.org/packages/"))
            self.assertTrue(pin.filename.startswith("vllm-0.34.0-"))
            self.assertTrue(pin.filename.endswith(f"manylinux_2_28_{arch}.whl"))
            self.assertEqual(pin.sha256, {
                "x86_64": "79ca4b3cd74aec08c4bf476bdf0cb15735b605ae5368526a2faae1e30f044ca2",
                "aarch64": "7d96231fc141ad4b3a441292b77362b285b335ca7d1b0e2ab441d4ebde82f405",
            }[arch])
        self.assertNotEqual(release_pins.vllm_wheel("x86_64").sha256,
                            release_pins.vllm_wheel("aarch64").sha256)
        with self.assertRaisesRegex(ValueError, "unsupported architecture"):
            release_pins.vllm_wheel("riscv64")
        for arch, expected in (
            ("x86_64", "c1d271311e83a8272ef2b596f28f1145599dde26acdcc38046bb306fc762475b"),
            ("aarch64", "c83a6cbd23f42e80015d7952c68addc8c4d5605fe13f8374c48d927024ddfe4c"),
        ):
            pin = release_pins.vllm_wheel(arch, version="0.35.0")
            self.assertTrue(pin.filename.startswith("vllm-0.35.0-"))
            self.assertEqual(pin.sha256, expected)
        with self.assertRaisesRegex(ValueError, "unsupported vLLM release pin"):
            release_pins.vllm_wheel("x86_64", version="0.33.0")
        for arch, alias, expected in (
            ("x86_64", "amd64", "b4a3d63c0ec9ff3fe67bcf3f2cdf981e310ee31204ecf16c356a4b8b8412f47c"),
            ("aarch64", "arm64", "c5578649fe2bf628cfc566886a53af5464b964cb42cacfdd4e8fe3580a38b6d2"),
        ):
            pin = release_pins.sglang_wheel(arch)
            self.assertEqual(pin, release_pins.sglang_wheel(alias))
            self.assertTrue(pin.url.startswith("https://files.pythonhosted.org/packages/"))
            self.assertEqual(pin.filename, f"sglang-1.0.0-cp312-cp312-manylinux_2_34_{arch}.whl")
            self.assertEqual(pin.sha256, expected)
        with self.assertRaisesRegex(ValueError, "unsupported architecture"):
            release_pins.sglang_wheel("riscv64")
        with self.assertRaisesRegex(ValueError, "unsupported SGLang release pin"):
            release_pins.sglang_wheel("x86_64", version="0.5.23")

    def fixture_pin(self):
        data = b"downloaded artifact bytes"
        return data, release_pins.WheelPin(
            "https://example.invalid/vllm.whl", hashlib.sha256(data).hexdigest())

    def test_download_checks_bytes_and_reuses_verified_file(self):
        data, pin = self.fixture_pin()
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory) / "downloads"
            with patch.object(release_pins.urllib.request, "urlopen", return_value=io.BytesIO(data)):
                path = release_pins.download_wheel(pin, destination)
            self.assertEqual(path, destination / "vllm.whl")
            self.assertEqual(path.read_bytes(), data)
            with patch.object(release_pins.urllib.request, "urlopen", side_effect=AssertionError("unexpected network")):
                self.assertEqual(release_pins.download_wheel(pin, destination), path)

    def test_download_mismatch_never_publishes_wheel(self):
        _, pin = self.fixture_pin()
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory)
            with patch.object(release_pins.urllib.request, "urlopen", return_value=io.BytesIO(b"corrupt")):
                with self.assertRaisesRegex(ValueError, "SHA256 mismatch"):
                    release_pins.download_wheel(pin, destination)
            self.assertEqual(list(destination.iterdir()), [])

    def test_existing_corrupt_wheel_is_rejected_without_network(self):
        _, pin = self.fixture_pin()
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory)
            (destination / pin.filename).write_bytes(b"corrupt cache")
            with patch.object(release_pins.urllib.request, "urlopen", side_effect=AssertionError("unexpected network")):
                with self.assertRaisesRegex(ValueError, "SHA256 mismatch"):
                    release_pins.download_wheel(pin, destination)

    def test_interrupted_download_removes_partial_file(self):
        _, pin = self.fixture_pin()
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory)
            with patch.object(release_pins.urllib.request, "urlopen", side_effect=OSError("network interrupted")):
                with self.assertRaisesRegex(OSError, "network interrupted"):
                    release_pins.download_wheel(pin, destination)
            self.assertEqual(list(destination.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
