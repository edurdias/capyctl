"""Capability probes against synthetic engine package trees (ADR 0008).

Owner decision 2026-09-23: engine installation files get no hard-coded hashes
and no permission rule; the internals keystone hooks are probed by shape at launch
and a missing one refuses only the dependent feature. Every tree here is a
synthetic stand-in written by the test (a "custom build" whose file bytes match
no stock release). These are CPU fixtures, never evidence that a build serves
a model or parks (AGENTS.md: CPU and fake tests are not qualification).
"""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

from runtime import engine_capabilities as capabilities
from runtime import sglang_server_args
from runtime import sglang_startup_guards


REPO = Path(__file__).resolve().parents[2]
TESTS = Path(__file__).resolve().parent
PROBE = REPO / "runtime" / "engine_capabilities.py"
RESERVED = (tuple(sglang_server_args._RESERVED_CONSTANT) + tuple(sglang_server_args._RESERVED_BOUND)
            + ("trust_remote_code", "tokenizer_worker_num"))


def write(root, relative, text):
    path = Path(root) / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(textwrap.dedent(text))


def sglang_tree(root, saver_hooks=True, marker="custom-build", layout="old", missing=(),
                drift=None, missing_routes=()):
    """Stand-in installed layouts, with strict native constructor keywords."""
    names = set(RESERVED) | {"dtype", "context_length", "trust_remote_code",
                             "tokenizer_worker_num", "detokenizer_worker_num",
                             "disable_prefill_cuda_graph", "disable_decode_cuda_graph",
                             "cuda_graph_backend_prefill", "cuda_graph_backend_decode",
                             "gated_launch_port"}
    if layout == "new":
        names.difference_update(("enable_dp_attention", "smg_grpc_mode",
                                 "smg_http_sidecar_port"))
        names.update(("attn_dp_size", "enable_http_worker_reuseport",
                      "weight_cache_mode", "weight_cache_socket"))
    elif layout == "both":
        names.add("attn_dp_size")
    names.difference_update(missing)
    fields = ", ".join(repr(name) for name in sorted(names))
    for package in ("sglang", "sglang/srt", "sglang/srt/entrypoints", "sglang/srt/utils",
                    "sglang/srt/observability", "sglang/srt/managers"):
        write(root, package + "/__init__.py", "# %s\n" % marker)
    write(root, "sglang/srt/server_args.py", f"""
        # {marker}: a patched ServerArgs record, not SGLang 0.5.20's bytes.
        class ServerArgs:
            __struct_fields__ = ({fields},)
            def __init__(self, **kwargs):
                assert not set(kwargs).difference(self.__struct_fields__)
                # Unsafe defaults make omission of a protection observable.
                self.grpc_mode = True
                self.grpc_port = 31000
                self.sidecar = "fixture_sidecar"
                self.sidecar_args = ["--listen"]
                self.__dict__.update(kwargs)
            @staticmethod
            def add_cli_args(parser):
                pass
            def resolve_once(self):
                self.cuda_graph_config = {{
                    phase: {{"backend": "disabled"}}
                    for phase in ("prefill", "decode")
                }}
                self.__dict__.update({drift or {}!r})
            def resolved_dict(self):
                return vars(self).copy()
        """)
    routes = ["/generate", "/v1/models"]
    if saver_hooks:
        routes += [path for path in capabilities.SGLANG_DEEP_ROUTES if path not in missing_routes]
    write(root, "sglang/srt/entrypoints/http_server.py", f"""
        # {marker}
        LAUNCHED = []
        class _Route:
            def __init__(self, path):
                self.path = path
        class _App:
            routes = [_Route(path) for path in {routes!r}]
        app = _App()
        def launch_server(server_args, run_scheduler_process_func=None):
            LAUNCHED.append(server_args)
        """)
    if saver_hooks:
        write(root, "sglang/srt/utils/torch_memory_saver_adapter.py", f"""
            # {marker}
            import torch_memory_saver
            import_error = None
            _memory_saver = torch_memory_saver.torch_memory_saver
            class TorchMemorySaverAdapter:
                @staticmethod
                def create(enable):
                    return _TorchMemorySaverAdapterReal()
            class _TorchMemorySaverAdapterReal(TorchMemorySaverAdapter):
                def region(self, tag, enable_cpu_backup=False):
                    pass
                def pause(self, tag):
                    pass
                def resume(self, tag):
                    pass
            """)
        write(root, "torch_memory_saver/__init__.py", """
            from .entrypoint import TorchMemorySaver
            torch_memory_saver = TorchMemorySaver()
            """)
        write(root, "torch_memory_saver/entrypoint.py", """
            class TorchMemorySaver:
                pass
            class _TorchMemorySaverImpl:
                pass
            """)
        write(root, "torch_memory_saver/hooks/__init__.py", "")
        write(root, "torch_memory_saver/hooks/mode_preload.py", "class HookUtilModePreload:\n    pass\n")
        write(root, "torch_memory_saver/binary_wrapper.py", "class BinaryWrapper:\n    pass\n")
        # The pool snapshot the SGLang 0.5.20 saver observation reads.
        write(root, "torch/__init__.py", "")
        write(root, "torch/cuda/__init__.py", "")
        write(root, "torch/cuda/memory.py", """
            class MemPool:
                def snapshot(self, include_traces=True):
                    return []
            """)
    else:
        # A build without the saver: SGLang's own fallback shape.
        write(root, "sglang/srt/utils/torch_memory_saver_adapter.py", f"""
            # {marker}
            import_error = ImportError("torch_memory_saver")
            class TorchMemorySaverAdapter:
                @staticmethod
                def create(enable):
                    return None
            """)
    write(root, "sglang/srt/observability/metrics_collector.py", f"""
        # {marker}
        NAMES = ("sglang:num_running_reqs", "sglang:num_queue_reqs", "sglang:token_usage")
        """)
    write(root, "sglang/srt/managers/scheduler.py", f"""
        # {marker}
        class Scheduler:
            def process_input_requests(self, recv_reqs):
                return None
            def run_event_loop(self):
                return None
        def run_scheduler_process(*args):
            return None
        """)


def probe_cli(engine, tree):
    result = subprocess.run([sys.executable, "-I", "-S", str(PROBE), engine, str(tree)],
                            capture_output=True, text=True, timeout=60)
    return result


class CapabilityProbeTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="keystone-capabilities-")
        self.addCleanup(self.directory.cleanup)
        self.tree = Path(self.directory.name) / "site-packages"

    # T21 T22: a custom SGLang build (bytes match no stock release) that keeps
    # the shapes keystone hooks reports every capability available.
    def test_custom_sglang_build_with_every_shape_is_fully_capable(self):
        sglang_tree(self.tree, saver_hooks=True)
        result = probe_cli("sglang", self.tree)
        self.assertEqual(result.returncode, 0, result.stderr)
        report = json.loads(result.stdout)
        self.assertEqual(report["schema"], capabilities.SCHEMA)
        self.assertEqual(report["engine"], "sglang")
        self.assertEqual(report["capabilities"],
                         {"core": [], "deep_park": [], "metrics": [], "observation": []})

    # T21 T22: a build without the memory saver hooks lacks only deep_park
    # (and the saver-backed observation); core serving remains available.
    def test_build_without_saver_hooks_lacks_only_deep_park(self):
        sglang_tree(self.tree, saver_hooks=False)
        result = probe_cli("sglang", self.tree)
        self.assertEqual(result.returncode, 0, result.stderr)
        report = json.loads(result.stdout)["capabilities"]
        self.assertEqual(report["core"], [])
        self.assertEqual(report["metrics"], [])
        self.assertIn("TorchMemorySaverAdapterReal.pause", report["deep_park"])
        self.assertIn("torch_memory_saver", report["deep_park"])
        self.assertIn("route:/release_memory_occupation", report["deep_park"])
        self.assertIn("TorchMemorySaver", report["observation"])
        # Labels are fixed probe names, never paths or exception text.
        self.assertNotIn(str(self.tree), result.stdout)

    # T21 T22 / ADR 0017 §2: probe the installed layout, not its version.
    def test_core_accepts_released_and_new_server_args_layouts(self):
        for layout in ("old", "both", "new"):
            with self.subTest(layout=layout):
                sglang_tree(self.tree, layout=layout)
                result = probe_cli("sglang", self.tree)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout)["capabilities"]["core"], [])

    # T21 T22: a missing old name is safe only with its replacement present.
    def test_core_refuses_layout_missing_both_names(self):
        for names in (("enable_dp_attention", "attn_dp_size"),
                      ("smg_grpc_mode", "grpc_mode"),
                      ("smg_http_sidecar_port", "sidecar")):
            with self.subTest(names=names):
                sglang_tree(self.tree, layout="new", missing=names)
                result = probe_cli("sglang", self.tree)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(json.loads(result.stdout)["capabilities"]["core"])

    def test_missing_engine_reports_every_capability_missing(self):
        self.tree.mkdir()
        result = probe_cli("sglang", self.tree)
        self.assertEqual(result.returncode, 0, result.stderr)
        report = json.loads(result.stdout)["capabilities"]
        self.assertTrue(all(report[name] for name in capabilities.ENGINES["sglang"]))

    def test_tensorfold_probe_names_its_destinations_and_never_parks(self):
        # ADR 0023 §1, T41: core checks the serve destinations keystone renders
        # or reserves; deep_park is always missing.
        import argparse
        parser = argparse.ArgumentParser()
        sub = parser.add_subparsers()
        serve = sub.add_parser("serve")
        for dest in capabilities.TENSORFOLD_DESTINATIONS:
            serve.add_argument("--" + dest.replace("_", "-"))
        report = capabilities.probe_tensorfold(parser, importer=lambda name: None)
        self.assertEqual(report.missing_labels("core"), ())
        self.assertEqual(report.missing_labels("deep_park"), ("unsupported",))
        bare = capabilities.probe_tensorfold(argparse.ArgumentParser(), importer=lambda name: None)
        self.assertIn("destination:context", bare.missing_labels("core"))

    # T21 T22 / ADR 0018 amendment A6: vLLM 0.35.0 removes `--log-config-file`
    # while keeping `--logging-config`. Core accepts either surface and fails
    # closed only when both are absent.
    def test_vllm_core_accepts_0350_logging_config_without_log_config_file(self):
        from runtime import vllm_entry
        base = frozenset(vllm_entry.RESERVED)
        self.assertEqual(capabilities.vllm_core(base | {"log_config_file"}, vllm_entry.RESERVED), ())
        self.assertEqual(capabilities.vllm_core(base | {"logging_config"}, vllm_entry.RESERVED), ())
        self.assertEqual(
            capabilities.vllm_core(base, vllm_entry.RESERVED),
            ("destination:logging_config",),
        )

    def test_malformed_invocation_is_refused_without_output(self):
        for argv in ([], ["mystery", "/x"], ["sglang", "relative"]):
            with self.subTest(argv=argv):
                result = subprocess.run([sys.executable, "-I", "-S", str(PROBE), *argv],
                                        capture_output=True, text=True, timeout=30)
                self.assertEqual(result.returncode, 2)
                self.assertEqual(result.stdout, "")

    def test_required_capabilities_follow_the_memory_saver_setting(self):
        self.assertEqual(capabilities.sglang_required({"memory_saver": True}),
                         ("core", "deep_park"))
        self.assertEqual(capabilities.sglang_required({"memory_saver": False}), ("core",))

    # T21 T22 / ADR 0019: `host_backed` parks with the memory saver too, so it
    # needs deep_park, whose probe reads the weights CPU backup field; a build
    # whose ServerArgs lacks that field lacks deep_park.
    def test_host_backed_needs_deep_park_including_the_weights_backup_field(self):
        self.assertEqual(capabilities.sglang_required(
            {"memory_saver": True, "cpu_weight_backup": True}), ("core", "deep_park"))
        import types
        arguments = types.SimpleNamespace(ServerArgs=type("ServerArgs", (), {
            "__struct_fields__": ("enable_memory_saver",)}))
        missing = capabilities.sglang_deep_park(arguments, None, lambda name: None)
        self.assertIn("ServerArgs.enable_weights_cpu_backup", missing)
        self.assertNotIn("ServerArgs.enable_memory_saver", missing)

    def test_record_fields_read_struct_and_dataclass_shapes(self):
        import dataclasses

        @dataclasses.dataclass
        class Record:
            enable_memory_saver: bool = False

        class Struct:
            __struct_fields__ = ("enable_memory_saver",)

        self.assertEqual(capabilities.record_fields(Record), {"enable_memory_saver"})
        self.assertEqual(capabilities.record_fields(Struct), {"enable_memory_saver"})
        self.assertIsNone(capabilities.record_fields(object))


ENTRY_SCRIPT = r"""
import io, importlib, json, os, sys
repo, tests, tree, memory_saver = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4] == "1"
mapped = sys.argv[5] == "1"
sys.path[:0] = [repo, tests]
sys.path.append(tree)
from unittest import mock
from runtime import sglang_entry as entry
from runtime import sglang_native_composition as composition
from runtime import sglang_server_args as server_args
import test_sglang_entry as fixtures

fixture = fixtures.LaunchFixture()
fixture.setUp()
settings = fixture.public["settings"]
settings["memory_saver"] = memory_saver
settings["cpu_weight_backup"] = False
settings["weight_restore"] = "disk_reload"
if sys.argv[6] == "1":
    total = 128 << 30
    ceiling = (total * 8 + 9) // 10
    settings["memory"].update(
        request_bytes=ceiling, static_bytes=ceiling, margin_bytes=0,
        share={"units": 8000000000, "total_bytes": total})

def guarded_import():
    return (importlib.import_module("sglang.srt.server_args"),
            importlib.import_module("sglang.srt.entrypoints.http_server"))

checked = mock.Mock()
mapper = server_args.construct_server_args
placement = server_args.ObservedPlacement(
    binding_id=fixture.public["binding_id"], incarnation=fixture.public["incarnation"],
    host_id=fixture.public["device"]["host_id"], hardware_fingerprint="hardware-v1",
    device_id="gpu0", memory_domain="uma", physical_gpu_uuid="GPU-selected",
    cuda_visible_uuids=("GPU-selected",), cuda_index=0)
def construct(spec, ignored, constructor, **kwargs):
    return mapper(spec, placement, constructor, available_bytes=128 << 30, **kwargs)
error = io.StringIO()
with mock.patch.object(composition, "enforce_closed_plugins"), \
        mock.patch.object(server_args, "total_memory_bytes", return_value=128 << 30), \
        mock.patch.object(entry, "_guarded_engine_import", side_effect=guarded_import), \
        mock.patch.object(entry, "_trusted_package_root",
                          return_value=os.path.join(tree, "sglang", "srt")), \
        mock.patch.object(server_args, "construct_server_args",
                          side_effect=construct if mapped else None, return_value=checked):
    status = entry.main(fixture.argv(), fixture.payloads().__getitem__, error)
launched = sys.modules.get("sglang.srt.entrypoints.http_server")
outcome = {"status": status, "stderr": error.getvalue(),
           "launched": len(launched.LAUNCHED) if launched else 0}
if mapped and launched.LAUNCHED:
    native = launched.LAUNCHED[0].resolved_dict()
    outcome["safe"] = {name: native[name] for name in (
        "host", "grpc_mode", "grpc_port", "sidecar", "sidecar_args",
        "attn_dp_size", "gated_launch_port", "enable_http_worker_reuseport",
        "weight_cache_mode", "weight_cache_socket", "mem_fraction_static") if name in native}
print(json.dumps(outcome))
"""


class SglangEntryCapabilityTests(unittest.TestCase):
    """The protected entry's launch boundary against synthetic custom builds."""

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="keystone-custom-sglang-")
        self.addCleanup(self.directory.cleanup)
        self.tree = Path(self.directory.name) / "venv" / "site-packages"

    def launch(self, memory_saver, mapped=False, fixed_share=False):
        result = subprocess.run(
            [sys.executable, "-I", "-S", "-c", ENTRY_SCRIPT, str(REPO), str(TESTS),
             str(self.tree), "1" if memory_saver else "0", "1" if mapped else "0",
             "1" if fixed_share else "0"],
            capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout.strip().splitlines()[-1])

    # T21 T22: a custom SGLang build launches both `restart_only` (no memory
    # saver) and `deep` (memory saver on); no source audit refuses it.
    def test_custom_build_launches_restart_only_and_deep(self):
        sglang_tree(self.tree, saver_hooks=True)
        for memory_saver in (False, True):
            with self.subTest(memory_saver=memory_saver):
                outcome = self.launch(memory_saver)
                self.assertEqual(outcome, {"status": 0, "stderr": "", "launched": 1})

    # T21 T22 / SPEC §9.1, ADR 0012: real mapping follows each core probe.
    def test_entry_accepts_each_layout_and_closes_new_control_surfaces(self):
        for layout in ("old", "both", "new"):
            with self.subTest(layout=layout):
                sglang_tree(self.tree, layout=layout)
                outcome = self.launch(False, mapped=True)
                self.assertEqual((outcome["status"], outcome["launched"]), (0, 1),
                                 outcome["stderr"])
                safe = {"host": "127.0.0.1", "grpc_mode": False, "grpc_port": None,
                        "sidecar": None, "sidecar_args": None, "gated_launch_port": None,
                        "mem_fraction_static": 0.0625}
                if layout in ("both", "new"):
                    safe.update(attn_dp_size=1)
                if layout == "new":
                    safe.update(enable_http_worker_reuseport=False,
                                weight_cache_mode="off", weight_cache_socket=None)
                self.assertEqual(outcome["safe"], safe)

    # T52 T22: the rebased fixed share is preserved through the new layout.
    def test_new_layout_keeps_the_fixed_memory_share(self):
        sglang_tree(self.tree, layout="new")
        outcome = self.launch(False, mapped=True, fixed_share=True)
        self.assertEqual((outcome["status"], outcome["launched"]), (0, 1), outcome["stderr"])
        self.assertEqual(outcome["safe"]["mem_fraction_static"], 0.8)


    # T21 T22: neither the entry nor admission accepts an absent protection.
    def test_entry_refuses_layout_missing_both_names(self):
        for names in (("enable_dp_attention", "attn_dp_size"),
                      ("smg_grpc_mode", "grpc_mode"),
                      ("smg_http_sidecar_port", "sidecar")):
            with self.subTest(names=names):
                sglang_tree(self.tree, layout="new", missing=names)
                outcome = self.launch(False, mapped=True)
                self.assertEqual((outcome["status"], outcome["launched"]), (1, 0))
                self.assertTrue(outcome["stderr"].startswith(
                    "sglang_startup_failed: capability_missing:core"), outcome["stderr"])

    # T21 T22: a newer resolver may not re-enable any pinned control surface.
    def test_entry_refuses_new_layout_control_surface_drift(self):
        for name, value in (("grpc_mode", True), ("grpc_port", 31000),
                            ("sidecar", "fixture_sidecar"), ("sidecar_args", ["--listen"]),
                            ("attn_dp_size", 2), ("gated_launch_port", 31001),
                            ("enable_http_worker_reuseport", True),
                            ("weight_cache_mode", "daemon"),
                            ("weight_cache_socket", "/tmp/fixture.sock")):
            with self.subTest(name=name):
                sglang_tree(self.tree, layout="new", drift={name: value})
                outcome = self.launch(False, mapped=True)
                self.assertEqual(outcome, {
                    "status": 1, "launched": 0,
                    "stderr": "sglang_startup_failed: effective_args_mismatch\n"})

    # T21 / SPEC §9.2: a new argument layout never substitutes for park routes.
    def test_new_layout_without_each_park_route_serves_restart_only(self):
        for path in capabilities.SGLANG_DEEP_ROUTES:
            with self.subTest(path=path):
                sglang_tree(self.tree, layout="new", missing_routes=(path,))
                outcome = self.launch(True, mapped=True)
                self.assertEqual((outcome["status"], outcome["launched"]), (1, 0))
                self.assertTrue(outcome["stderr"].startswith(
                    "sglang_startup_failed: capability_missing:deep_park"), outcome["stderr"])
                self.assertEqual(self.launch(False, mapped=True)["status"], 0)


    # T21 T22 T37: a group-writable engine installation is accepted; there is
    # no permission rule on engine installation files (ADR 0008).
    def test_group_writable_installation_is_accepted(self):
        sglang_tree(self.tree, saver_hooks=True)
        for directory, _, files in os.walk(self.directory.name):
            os.chmod(directory, 0o775)
            for name in files:
                os.chmod(os.path.join(directory, name), 0o664)
        self.assertEqual(self.launch(True), {"status": 0, "stderr": "", "launched": 1})

    # T21 T22: without the saver hooks a `deep` launch is refused with the
    # typed closed reason and a hint; `restart_only` still serves.
    def test_build_without_saver_hooks_refuses_deep_and_serves_restart_only(self):
        sglang_tree(self.tree, saver_hooks=False)
        refused = self.launch(True)
        self.assertEqual(refused["status"], 1)
        self.assertEqual(refused["launched"], 0)
        self.assertTrue(refused["stderr"].startswith(
            "sglang_startup_failed: capability_missing:deep_park ("), refused["stderr"])
        self.assertIn("restart_only", refused["stderr"])
        self.assertNotIn(str(self.tree), refused["stderr"])
        self.assertEqual(self.launch(False), {"status": 0, "stderr": "", "launched": 1})

    # MG5 / T21: a saver preload's CUDA dependency must resolve before Python
    # can import torch. Real ELF loading, synthetic CPU libraries, no CUDA.
    def test_deep_spawn_resolves_wheel_runtime_before_python_imports(self):
        sglang_tree(self.tree, saver_hooks=True)
        library_dir = self.tree / "nvidia" / "cu13" / "lib"
        library_dir.mkdir(parents=True)
        # A private SONAME prevents a system toolkit from satisfying the control.
        soname = "libcudart.so.135791"
        source = Path(self.directory.name) / "runtime.c"
        source.write_text("int keystone_fixture_cuda(void) { return 37; }\n")
        subprocess.run(["cc", "-shared", "-fPIC", "-Wl,-soname," + soname,
                        "-o", str(library_dir / soname), str(source)],
                       check=True, capture_output=True)
        source.write_text(
            "#include <unistd.h>\nextern int keystone_fixture_cuda(void);\n"
            "__attribute__((constructor)) static void ready(void) {\n"
            "  if (keystone_fixture_cuda() != 37) _exit(19);\n}\n")
        preload = self.tree / "torch_memory_saver_hook_mode_preload_cu13.abi3.so"
        subprocess.run(["cc", "-shared", "-fPIC", "-o", str(preload), str(source),
                        "-L" + str(library_dir), "-l:" + soname],
                       check=True, capture_output=True)
        write(self.tree, "nvidia_cuda_runtime-13.0.dist-info/METADATA",
              "Name: nvidia-cuda-runtime\nVersion: 13.0\n")
        write(self.tree, "nvidia_cuda_runtime-13.0.dist-info/RECORD",
              f"nvidia/cu13/lib/{soname},,\n")
        control_env = {key: value for key, value in os.environ.items()
                       if key not in ("LD_PRELOAD", "LD_LIBRARY_PATH")}
        control_env["LD_PRELOAD"] = str(preload)
        control = subprocess.run([sys.executable, "-IS", "-c", "pass"],
                                 env=control_env, capture_output=True, timeout=15)
        self.assertNotEqual(control.returncode, 0)
        self.assertIn(soname.encode(), control.stderr)
        launch = self.tree / "sglang/srt/entrypoints/http_server.py"
        with launch.open("a") as stream:
            stream.write(textwrap.dedent(f"""
                import os, subprocess, sys
                os.environ["LD_LIBRARY_PATH"] = "/untrusted::;$ORIGIN"
                def launch_server(server_args, run_scheduler_process_func=None):
                    assert os.environ.get("LD_LIBRARY_PATH") == {str(library_dir)!r}
                    os.environ["LD_PRELOAD"] = {str(preload)!r}
                    try:
                        for rank in range(2):
                            child = subprocess.run(
                                [sys.executable, "-IS", "-c",
                                 "import sys; assert 'torch' not in sys.modules; print('scheduler-ready')"],
                                capture_output=True, timeout=15)
                            assert child.returncode == 0, child.stderr
                            assert child.stdout == b"scheduler-ready\\n"
                    finally:
                        os.environ.pop("LD_PRELOAD", None)
                    LAUNCHED.append(server_args)
                """))
        self.assertEqual(self.launch(True), {"status": 0, "stderr": "", "launched": 1})

    def test_saver_loader_path_uses_only_selected_runtime_wheel_records(self):
        library = self.tree / "vendor-layout" / "libcudart.so.12"
        library.parent.mkdir(parents=True)
        library.write_bytes(b"fixture")
        outside = Path(self.directory.name) / "outside" / "libcudart.so.13"
        outside.parent.mkdir()
        outside.write_bytes(b"not selected")
        escaped = self.tree / "escape"
        escaped.symlink_to(outside.parent, target_is_directory=True)
        expanded = self.tree / "$ORIGIN" / "libcudart.so.13"
        expanded.parent.mkdir()
        expanded.write_bytes(b"not a literal loader path")
        write(self.tree, "nvidia_cuda_runtime_cu12-12.0.dist-info/METADATA",
              "Name: nvidia-cuda-runtime-cu12\nVersion: 12.0\n")
        write(self.tree, "nvidia_cuda_runtime_cu12-12.0.dist-info/RECORD",
              "vendor-layout/libcudart.so.12,,\nescape/libcudart.so.13,,\n"
              "$ORIGIN/libcudart.so.13,,\n../../outside/libcudart.so.13,,\n")
        # A non-runtime distribution cannot contribute a loader directory.
        write(self.tree, "unrelated-1.0.dist-info/METADATA",
              "Name: unrelated\nVersion: 1.0\n")
        write(self.tree, "unrelated-1.0.dist-info/RECORD", "other/libcudart.so.13,,\n")
        write(self.tree, "other/libcudart.so.13", "not the CUDA runtime wheel")
        # Merely making another installation importable must not select it.
        other = Path(self.directory.name) / "other-installation"
        write(other, "nvidia_cuda_runtime-13.0.dist-info/METADATA",
              "Name: nvidia-cuda-runtime\nVersion: 13.0\n")
        write(other, "nvidia_cuda_runtime-13.0.dist-info/RECORD", "lib/libcudart.so.13,,\n")
        write(other, "lib/libcudart.so.13", "not the selected installation")
        write(self.tree, "nvidia/__init__.py", "raise AssertionError('imported vendor')\n")
        write(self.tree, "runtime.pth", "import nowhere; raise AssertionError('ran hook')\n")
        with mock.patch.dict(os.environ, {"LD_LIBRARY_PATH": "/ambient::;$ORIGIN"}), \
                mock.patch.object(sys, "path", [str(other), *sys.path]):
            sglang_startup_guards.prepare_saver_library_path(str(self.tree))
            self.assertEqual(os.environ["LD_LIBRARY_PATH"], str(library.parent))

    def test_saver_without_a_wheel_runtime_removes_ambient_loader_path(self):
        self.tree.mkdir(parents=True)
        with mock.patch.dict(os.environ, {"LD_LIBRARY_PATH": "/ambient::;$ORIGIN"}):
            sglang_startup_guards.prepare_saver_library_path(str(self.tree))
            self.assertNotIn("LD_LIBRARY_PATH", os.environ)

    # T22: a build missing an interface every launch needs is refused for any
    # tier with its own closed category.
    def test_build_missing_core_refuses_every_launch(self):
        sglang_tree(self.tree, saver_hooks=True)
        (self.tree / "sglang/srt/server_args.py").write_text(
            "class ServerArgs:\n    __struct_fields__ = ('host',)\n")
        for memory_saver in (False, True):
            with self.subTest(memory_saver=memory_saver):
                outcome = self.launch(memory_saver)
                self.assertEqual((outcome["status"], outcome["launched"]), (1, 0))
                self.assertTrue(outcome["stderr"].startswith(
                    "sglang_startup_failed: capability_missing:core"), outcome["stderr"])


if __name__ == "__main__":
    unittest.main()
