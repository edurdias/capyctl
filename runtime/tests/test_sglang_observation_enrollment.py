"""Scheduler observation enrollment, end to end over the real listener, with fakes.

The scheduler, saver chain and CUDA driver are the stand-ins of
test_sglang_saver_residency; the enrollment, bridge, key-mode transport,
protected listener and record are real. CPU fixtures, never qualification.
"""
import json
import os
from pathlib import Path
import socket
import stat
import struct
import sys
import tempfile
import threading
import types
import unittest
from unittest import mock

from runtime import sglang_entry as entry
from runtime import sglang_observation_enrollment as enrollment
from runtime import sglang_saver_residency as residency
from runtime.sglang_observation_transport import observation_key, request_proof
from test_sglang_saver_residency import Fakes

BINDING = "01K00000000000000000000001"
INCARNATION = "01K00000000000000000000002"


class EnrollmentTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="obs-", dir=Path.home())
        self.addCleanup(self.directory.cleanup)
        os.chmod(self.directory.name, 0o700)
        library = Path(self.directory.name) / "torch_memory_saver_hook_mode_preload_cu13.abi3.so"
        library.write_bytes(b"preload library bytes")
        self.library = str(library)
        self.fakes = Fakes(self)
        self.fakes.impl._binary_wrapper.cdll._name = self.library
        mock.patch.object(residency, "CudaDriver", return_value=self.fakes.driver).start()
        mock.patch.dict(os.environ, {"LD_PRELOAD": self.library}).start()
        mock.patch.dict(os.environ).start()
        enrollment.clear_environment()
        self.addCleanup(self.close_all)

    def close_all(self):
        while enrollment._ENROLLED:
            enrollment._ENROLLED.pop().close()

    def scope(self):
        self.assertTrue(enrollment.entry_environment(self.directory.name, BINDING, INCARNATION))

    def ask(self, proof=None, request_id="read-1", version=2, secret="a" * 64, directory=None,
            name=BINDING):
        """One request from a client thread while this thread, the one that
        enrolled (the scheduler thread), ticks the safe point. The client
        connects through its own descriptor of the directory, as the host does,
        so a directory of any length is reachable."""
        answers = []
        directory = self.directory.name if directory is None else directory

        def client():
            connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            connection.settimeout(3)
            parent = os.open(directory, os.O_PATH | os.O_DIRECTORY | os.O_CLOEXEC)
            try:
                connection.connect(f"/proc/self/fd/{parent}/{name}.sock")
            finally:
                os.close(parent)
            key = observation_key(secret, BINDING, INCARNATION)
            body = dict(version=version, request_id=request_id, timeout_ms=1000,
                        proof=proof or request_proof(key, BINDING, INCARNATION, request_id))
            raw = json.dumps(body).encode()
            connection.sendall(struct.pack("!I", len(raw)) + raw)
            data = bytearray()
            while True:
                try:
                    chunk = connection.recv(65540)
                except (ConnectionResetError, socket.timeout):
                    break
                if not chunk:
                    break
                data.extend(chunk)
            connection.close()
            answers.append(json.loads(data[4:]) if data else None)
        thread = threading.Thread(target=client)
        thread.start()
        while thread.is_alive():
            self.fakes.scheduler.process_input_requests([])
            thread.join(0.005)
        return answers[0]

    # T22 T16: the enrolled scheduler answers key-mode observations of its
    # saver's real mappings, and a release the driver confirms reads as zero.
    def test_enrolled_scheduler_serves_keyed_observations_and_writes_its_record(self):
        self.scope()
        self.assertTrue(enrollment.enroll(self.fakes.scheduler))
        record_path = Path(self.directory.name) / (BINDING + ".json")
        self.assertEqual(stat.S_IMODE(record_path.stat().st_mode), 0o600)
        record = json.loads(record_path.read_text())
        self.assertEqual(record["binding_id"], BINDING)
        self.assertEqual(record["incarnation_id"], INCARNATION)
        self.assertEqual(record["owner"]["pid"], os.getpid())
        self.assertEqual(record["library_path"], self.library)
        self.assertEqual(record["socket"], BINDING + ".sock")
        resident = self.ask()
        self.assertEqual(resident["version"], 2)
        self.assertEqual(resident["status"], "observed")
        self.assertEqual(resident["observation"]["allocations"]["mapped_bytes"], 28672)
        self.fakes.driver.unmapped |= {0x1000_0000, 0x2000_0000, 0x3000_0000}
        released = self.ask(request_id="read-2")
        self.assertEqual(released["observation"]["allocations"]["mapped_bytes"], 0)
        self.assertEqual(released["observation"]["allocations"]["virtual_bytes"], 28672)

    # T22 T20 (found live 2026-10-14): a state directory long enough to put
    # `<dir>/<binding>.sock` past the 108-byte `sun_path` once left the launch
    # unenrolled without a word, and every park was refused as not quiescent.
    # The listener binds through its own descriptor of the directory instead.
    def test_a_long_observation_directory_still_enrolls(self):
        import io
        deep = Path(self.directory.name)
        for name in ("s" * 60, "state", "observation"):
            deep = deep / name
            deep.mkdir(mode=0o700)
            os.chmod(deep, 0o700)
        directory = str(deep)
        self.assertGreater(len(os.fsencode(os.path.join(directory, BINDING + ".sock"))), 108)
        stderr = io.StringIO()
        with mock.patch.object(sys, "stderr", stderr):
            self.assertTrue(enrollment.entry_environment(directory, BINDING, INCARNATION))
            self.assertTrue(enrollment.enroll(self.fakes.scheduler))
        self.assertEqual(stderr.getvalue(), "")
        self.assertTrue(stat.S_ISSOCK((deep / (BINDING + ".sock")).lstat().st_mode))
        self.assertEqual(json.loads((deep / (BINDING + ".json")).read_text())["socket"],
                         BINDING + ".sock")
        self.assertEqual(self.ask(directory=directory)["status"], "observed")

    # T22 T20 (found live 2026-10-14): a scope the entry cannot publish names
    # why on the engine's own log, with fixed words only, instead of leaving
    # the launch silently unenrolled.
    def test_an_unpublishable_scope_names_its_reason(self):
        import io
        os.chmod(self.directory.name, 0o750)
        missing = os.path.join(self.directory.name, "absent")
        for args, code in (((self.directory.name, BINDING, INCARNATION), "directory_mode"),
                           ((missing, BINDING, INCARNATION), None),
                           (("relative", BINDING, INCARNATION), "directory_path"),
                           ((self.directory.name, BINDING, INCARNATION, "cpu"), "weight_restore")):
            stderr = io.StringIO()
            with self.subTest(code=code), mock.patch.object(sys, "stderr", stderr):
                self.assertFalse(enrollment.entry_environment(*args))
                event = json.loads(stderr.getvalue())
                self.assertEqual((event["event"], event["stage"], event["code"]),
                                 ("keystone_saver_enrollment_refused", "scope", code))
                self.assertNotIn(self.directory.name, stderr.getvalue())
        self.assertNotIn(enrollment.ENV_SCOPE, os.environ)

    # T22 / ADR 0019: a host_backed launch's scope carries its declared
    # `cpu_backup` restore, so its weights backup is observed; the same saver
    # under a scope that declared a disk reload is never observed.
    def test_scope_carries_the_declared_weight_restore(self):
        from test_sglang_saver_residency import ServerArgs, host_backed_pools
        self.fakes.impl._mem_pools = host_backed_pools()
        self.fakes.scheduler.server_args = ServerArgs(enable_weights_cpu_backup=True)
        self.assertTrue(enrollment.entry_environment(self.directory.name, BINDING, INCARNATION,
                                                     "cpu_backup"))
        self.assertEqual(os.environ[enrollment.ENV_RESTORE], "cpu_backup")
        self.assertTrue(enrollment.enroll(self.fakes.scheduler))
        observed = self.ask()
        self.assertEqual(observed["status"], "observed")
        self.assertEqual(observed["observation"]["allocations"]["mapped_bytes"], 20480)

    def test_a_disk_reload_scope_refuses_a_weights_backup(self):
        from test_sglang_saver_residency import ServerArgs, host_backed_pools
        self.fakes.impl._mem_pools = host_backed_pools()
        self.fakes.scheduler.server_args = ServerArgs(enable_weights_cpu_backup=True)
        self.scope()
        self.assertEqual(os.environ[enrollment.ENV_RESTORE], "disk_reload")
        self.assertTrue(enrollment.enroll(self.fakes.scheduler))
        self.assertNotEqual((self.ask() or {}).get("status"), "observed")

    # ADR 0014 A17: a speculative scheduler enrolls under a resident-weights
    # scope and is observed; under a disk-reload scope it is refused.
    def test_a_speculative_scheduler_enrolls_only_with_resident_weights(self):
        from test_sglang_saver_residency import ServerArgs
        self.fakes.scheduler.server_args = ServerArgs(speculative_algorithm="DFLASH")
        self.assertTrue(enrollment.entry_environment(self.directory.name, BINDING, INCARNATION,
                                                     "resident"))
        self.assertEqual(os.environ[enrollment.ENV_RESTORE], "resident")
        self.assertTrue(enrollment.enroll(self.fakes.scheduler))
        self.assertEqual(self.ask()["status"], "observed")

    def test_a_speculative_scheduler_under_a_disk_reload_scope_is_refused(self):
        from test_sglang_saver_residency import ServerArgs
        self.fakes.scheduler.server_args = ServerArgs(speculative_algorithm="DFLASH")
        self.scope()
        self.assertFalse(enrollment.enroll(self.fakes.scheduler))

    def test_an_unknown_weight_restore_publishes_no_scope(self):
        self.assertFalse(enrollment.entry_environment(self.directory.name, BINDING, INCARNATION,
                                                      "cpu"))
        self.assertNotIn(enrollment.ENV_SCOPE, os.environ)
        os.environ[enrollment.ENV_DIR] = self.directory.name
        os.environ[enrollment.ENV_SCOPE] = BINDING + ":" + INCARNATION
        self.assertIsNone(enrollment._scope(), "a scope without its restore is no scope")

    # T20: a request without the launch's key proof, or in the enrolled-peer
    # protocol, gets no answer at all.
    def test_requests_without_the_launch_key_are_denied(self):
        self.scope()
        self.assertTrue(enrollment.enroll(self.fakes.scheduler))
        self.assertIsNone(self.ask(proof="0" * 64))
        self.assertIsNone(self.ask(request_id="read-3", version=1))
        self.assertEqual(self.ask(request_id="read-4")["status"], "observed")

    # T22: anything short of a validated private scope enrolls nothing, and the
    # engine keeps serving (the host then refuses Park unchanged).
    def test_enrollment_fails_closed_without_a_valid_scope(self):
        self.assertFalse(enrollment.enroll(self.fakes.scheduler))
        os.chmod(self.directory.name, 0o750)
        self.assertFalse(enrollment.entry_environment(self.directory.name, BINDING, INCARNATION))
        os.chmod(self.directory.name, 0o700)
        self.assertFalse(enrollment.entry_environment("relative", BINDING, INCARNATION))
        self.scope()
        self.fakes.scheduler.server_args = type(self.fakes.scheduler.server_args)(tp_size=2)
        self.assertFalse(enrollment.enroll(self.fakes.scheduler))
        self.assertEqual(os.listdir(self.directory.name), [Path(self.library).name])

    # ADR 0014 amendment A15 (found live 2026-10-03): a scheduler outside the
    # observed topology (here speculative decoding under a disk-reload scope,
    # amendment A17) is not enrolled, and the
    # engine's log says at which stage, with fixed words only.
    def test_a_refused_enrollment_names_its_stage(self):
        import io
        self.scope()
        self.fakes.scheduler.server_args = type(self.fakes.scheduler.server_args)(
            speculative_algorithm="DFLASH")
        stderr = io.StringIO()
        with mock.patch.object(sys, "stderr", stderr):
            self.assertFalse(enrollment.enroll(self.fakes.scheduler))
        self.assertEqual(os.listdir(self.directory.name), [Path(self.library).name])
        lines = stderr.getvalue().splitlines()
        self.assertEqual(len(lines), 1, lines)
        self.assertEqual(json.loads(lines[0]), {
            "event": "keystone_saver_enrollment_refused", "stage": "install",
            "error": "BridgeError", "code": "topology"})
        self.assertNotIn(self.directory.name, stderr.getvalue())
        # A launch outside any scope is not an enrollment, so it logs nothing.
        enrollment.clear_environment()
        stderr = io.StringIO()
        with mock.patch.object(sys, "stderr", stderr):
            self.assertFalse(enrollment.enroll(self.fakes.scheduler))
        self.assertEqual(stderr.getvalue(), "")

    def test_scheduler_target_enrolls_after_construction_before_the_event_loop(self):
        events = []

        class Scheduler:
            def run_event_loop(self):
                events.append("loop")

        def run_scheduler_process(*args):
            events.append(("run", args))
            Scheduler().run_event_loop()

        loaded = types.ModuleType("sglang.srt.managers.scheduler")
        loaded.Scheduler = Scheduler
        loaded.run_scheduler_process = run_scheduler_process
        mock.patch.dict(sys.modules, {loaded.__name__: loaded,
                                      "sglang.srt.managers": types.ModuleType("m")}).start()
        sys.modules["sglang.srt.managers"].scheduler = loaded
        mock.patch.object(enrollment, "enroll", side_effect=lambda s: events.append("enroll")).start()
        self.scope()
        enrollment.run_enrolled_scheduler(1, 2)
        self.assertEqual(events, [("run", (1, 2)), "enroll", "loop"])

    def test_entry_hands_launch_server_the_target_only_for_an_enrollable_launch(self):
        class Spec:
            _observation_secret = None

            def __init__(self, saver, restore="disk_reload"):
                self._public_json = json.dumps(dict(binding_id=BINDING, incarnation=INCARNATION,
                                                    settings=dict(memory_saver=saver,
                                                                  weight_restore=restore)))

        class Launch:
            def launch_server(self, server_args, run_scheduler_process_func=None):
                pass

        class OldLaunch:
            def launch_server(self, server_args):
                pass

        os.environ[enrollment.ENV_DIR] = self.directory.name
        self.assertIs(entry._observation_target(Spec(True), Launch()),
                      enrollment.run_enrolled_scheduler)
        self.assertEqual(os.environ[enrollment.ENV_SCOPE], BINDING + ":" + INCARNATION)
        self.assertEqual(os.environ[enrollment.ENV_RESTORE], "disk_reload")
        os.environ[enrollment.ENV_DIR] = self.directory.name
        self.assertIs(entry._observation_target(Spec(True, "cpu_backup"), Launch()),
                      enrollment.run_enrolled_scheduler)
        self.assertEqual(os.environ[enrollment.ENV_RESTORE], "cpu_backup")
        for spec, launch in ((Spec(False), Launch()), (Spec(True), OldLaunch())):
            os.environ[enrollment.ENV_DIR] = self.directory.name
            self.assertIsNone(entry._observation_target(spec, launch))
            self.assertNotIn(enrollment.ENV_SCOPE, os.environ)
            self.assertNotIn(enrollment.ENV_DIR, os.environ)
            self.assertNotIn(enrollment.ENV_RESTORE, os.environ)

    # ---------------------------------------- ADR 0028 §12 (R12): group ranks

    WORKER_SECRET = "w" * 64

    def group_scope(self, group=(2, 1, 2)):
        self.assertTrue(enrollment.entry_environment(self.directory.name, BINDING, INCARNATION,
                                                     group=group))
        self.assertEqual(os.environ[enrollment.ENV_GROUP], ":".join(map(str, group)))

    # T22: a TP 2 head (admin credential) and worker (observation credential,
    # no API or admin key) each enroll, write their record and serve
    # observations keyed by their own credential only.
    def test_head_and_worker_group_ranks_enroll(self):
        from test_sglang_saver_residency import ServerArgs
        self.addCleanup(enrollment._SECRET.clear)
        for rank, secret in ((0, "a" * 64), (1, self.WORKER_SECRET)):
            with self.subTest(rank=rank):
                self.close_all()
                for name in os.listdir(self.directory.name):
                    if name.startswith(BINDING):
                        os.unlink(os.path.join(self.directory.name, name))
                enrollment._SECRET.clear()
                if rank:
                    enrollment._SECRET.append(enrollment.ObservationSecret(secret))
                # Each rank is its own scheduler process.
                self.fakes = Fakes(self)
                self.fakes.impl._binary_wrapper.cdll._name = self.library
                mock.patch.object(residency, "CudaDriver",
                                  return_value=self.fakes.driver).start()
                self.fakes.scheduler.server_args = ServerArgs(
                    tp_size=2, admin_api_key=None if rank else "a" * 64)
                self.group_scope()
                self.assertTrue(enrollment.enroll(self.fakes.scheduler))
                record = json.loads((Path(self.directory.name) / (BINDING + ".json")).read_text())
                self.assertEqual(record["binding_id"], BINDING)
                self.assertEqual(self.ask(secret=secret)["status"], "observed")
                if rank:
                    self.assertIsNone(self.ask(request_id="read-2", secret="a" * 64))

    # T22: without its observation credential a keyless worker enrolls nothing.
    def test_a_keyless_worker_without_its_credential_enrolls_nothing(self):
        from test_sglang_saver_residency import ServerArgs
        self.fakes.scheduler.server_args = ServerArgs(tp_size=2, admin_api_key=None)
        self.group_scope()
        self.assertFalse(enrollment.enroll(self.fakes.scheduler))
        self.assertEqual(os.listdir(self.directory.name), [Path(self.library).name])

    # T22: a scheduler whose topology differs from the descriptor's group, or a
    # host running more than one rank of it, is refused at install.
    def test_a_topology_other_than_the_group_is_refused(self):
        from test_sglang_saver_residency import ServerArgs
        for args, group in ((dict(tp_size=2), (1, 2, 2)), (dict(tp_size=1), (2, 1, 2)),
                            (dict(tp_size=2, pp_size=2), (2, 2, 2)),
                            (dict(tp_size=2, dp_size=2), (2, 1, 2))):
            with self.subTest(args=args, group=group):
                self.fakes.scheduler.server_args = ServerArgs(**args)
                self.group_scope(group)
                self.assertFalse(enrollment.enroll(self.fakes.scheduler))
        self.assertFalse(enrollment.entry_environment(self.directory.name, BINDING,
                                                      INCARNATION, group=(2, 1, 1)))

    # T39: a single-rank scope publishes no group and keeps the 1/1 pin.
    def test_single_rank_keeps_its_topology_pin(self):
        from test_sglang_saver_residency import ServerArgs
        self.scope()
        self.assertNotIn(enrollment.ENV_GROUP, os.environ)
        self.fakes.scheduler.server_args = ServerArgs(tp_size=2)
        self.assertFalse(enrollment.enroll(self.fakes.scheduler))

    # T22: the worker's scheduler target keeps its credential in its own
    # process and never hands it to SGLang.
    def test_the_worker_target_keeps_its_credential_from_sglang(self):
        self.addCleanup(enrollment._SECRET.clear)
        calls = []
        loaded = types.ModuleType("sglang.srt.managers.scheduler")
        loaded.Scheduler = type("Scheduler", (), {"run_event_loop": lambda self: None})
        loaded.run_scheduler_process = lambda *args, **kwargs: calls.append((args, kwargs))
        mock.patch.dict(sys.modules, {loaded.__name__: loaded,
                                      "sglang.srt.managers": types.ModuleType("m")}).start()
        sys.modules["sglang.srt.managers"].scheduler = loaded
        enrollment.scheduler_target(self.WORKER_SECRET)(1, 2, writer=3)
        self.assertEqual(calls, [((1, 2), {"writer": 3})])
        self.assertEqual(enrollment._SECRET[0]._value, self.WORKER_SECRET)
        self.assertIs(enrollment.scheduler_target(), enrollment.run_enrolled_scheduler)

    # ------------------------- ADR 0035 §9: ranks of a launch on several GPUs

    # T46 T22: every scheduler of a launch on two GPUs enrolls its own saver
    # map, rank 0 under the binding's names and rank 1 under `.rank1`, each
    # answering keyed observations of its own map.
    def test_every_rank_of_a_launch_on_several_gpus_enrolls(self):
        from test_sglang_saver_residency import ServerArgs
        for rank in (0, 1):
            with self.subTest(rank=rank):
                self.close_all()
                self.fakes = Fakes(self)
                self.fakes.impl._binary_wrapper.cdll._name = self.library
                mock.patch.object(residency, "CudaDriver",
                                  return_value=self.fakes.driver).start()
                self.fakes.scheduler.server_args = ServerArgs(tp_size=2,
                                                              admin_api_key="a" * 64)
                if rank == 0:
                    self.fakes.scheduler.tp_rank = rank
                else:
                    # SGLang 0.5.22 keeps ranks in its published process context,
                    # not on Scheduler. Exercise the same real enrollment/socket.
                    context = types.ModuleType("sglang.srt.runtime_context")
                    context.get_parallel = lambda: types.SimpleNamespace(tp_rank=rank)
                    mock.patch.dict(sys.modules, {context.__name__: context}).start()
                self.assertTrue(enrollment.entry_environment(
                    self.directory.name, BINDING, INCARNATION, tensor_parallel=2))
                self.assertEqual(os.environ[enrollment.ENV_TP], "2")
                self.assertTrue(enrollment.enroll(self.fakes.scheduler))
                name = enrollment.enrollment_name(BINDING, rank)
                self.assertEqual(name, BINDING if rank == 0 else BINDING + ".rank1")
                record = json.loads((Path(self.directory.name) / (name + ".json")).read_text())
                self.assertEqual((record["binding_id"], record["socket"]),
                                 (BINDING, name + ".sock"))
                self.assertEqual(self.ask(name=name)["status"], "observed")
        names = sorted(os.listdir(self.directory.name))
        self.assertIn(BINDING + ".rank1.json", names)
        self.assertIn(BINDING + ".json", names)

    # T46 T22: unavailable or invalid process-local rank is never rank zero.
    def test_missing_scheduler_rank_requires_a_valid_parallel_context(self):
        from test_sglang_saver_residency import ServerArgs
        self.fakes.scheduler.server_args = ServerArgs(tp_size=2)
        self.fakes.scheduler.__dict__.pop("tp_rank", None)
        for rank in (None, True, -1, 2):
            with self.subTest(rank=rank):
                context = types.ModuleType("sglang.srt.runtime_context")
                context.get_parallel = lambda: types.SimpleNamespace(tp_rank=rank)
                with mock.patch.dict(sys.modules, {context.__name__: context}):
                    self.assertTrue(enrollment.entry_environment(
                        self.directory.name, BINDING, INCARNATION, tensor_parallel=2))
                    self.assertFalse(enrollment.enroll(self.fakes.scheduler))
        with mock.patch.dict(sys.modules, {"sglang.srt.runtime_context": None}):
            self.assertTrue(enrollment.entry_environment(
                self.directory.name, BINDING, INCARNATION, tensor_parallel=2))
            self.assertFalse(enrollment.enroll(self.fakes.scheduler))
        self.assertFalse(list(Path(self.directory.name).glob("*.json")))

    # T46 T22: a rank outside the plan, a scheduler whose tp_size is not the
    # plan's N, and a scope that is no launch on several GPUs enroll nothing.
    def test_a_rank_or_topology_other_than_the_plan_is_refused(self):
        from test_sglang_saver_residency import ServerArgs
        for tp_size, rank in ((2, 2), (2, -1), (2, None), (2, True), (1, 0), (4, 0)):
            with self.subTest(tp_size=tp_size, rank=rank):
                self.fakes.scheduler.server_args = ServerArgs(tp_size=tp_size)
                self.fakes.scheduler.tp_rank = rank
                self.assertTrue(enrollment.entry_environment(
                    self.directory.name, BINDING, INCARNATION, tensor_parallel=2))
                self.assertFalse(enrollment.enroll(self.fakes.scheduler))
        for options in ({"tensor_parallel": 1}, {"tensor_parallel": 65},
                        {"tensor_parallel": "2"},
                        {"tensor_parallel": 2, "group": (2, 1, 2)}):
            with self.subTest(options=options):
                enrollment.clear_environment()
                self.assertFalse(enrollment.entry_environment(
                    self.directory.name, BINDING, INCARNATION, **options))
                self.assertNotIn(enrollment.ENV_TP, os.environ)


if __name__ == "__main__":
    unittest.main()
