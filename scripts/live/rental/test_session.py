"""CPU-only runner checks, never native-engine qualification."""
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import shutil
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("rental_session", HERE / "session.py")
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class SessionTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.identity = {"disk": "disk-one", "host": "host-one", "machine": "machine-one",
                         "root_inode": 4, "state_inode": 5, "token": "session-one", "boot": "boot-one"}
        self.state = module.new_state(self.identity, "0.2.1", False, 14400)

    def test_stages_cannot_skip_priority(self):
        with self.assertRaisesRegex(ValueError, "order"):
            module.complete_stage(self.state, "b")
        module.complete_stage(self.state, "setup")
        self.assertEqual(module.next_action(self.state), "a-old-before")

    def test_e_continuations_never_replay_prior_machine_stages_or_reboot(self):
        for optional, mode, expected in ((False, "continuation-e", ["setup", "e"]),
                                         (True, "continuation-de", ["setup", "e", "d"])):
            with self.subTest(mode=mode):
                state = module.new_state(self.identity, "0.2.2", optional, 1800, mode=mode)
                self.assertIn("Separate session and machine", state["session_scope"])
                for stage in expected:
                    self.assertEqual(module.next_action(state), stage)
                    module.complete_stage(state, stage)
                self.assertEqual(module.next_action(state), "done")
        for optional, mode in ((True, "continuation-e"), (False, "continuation-de")):
            with self.assertRaises(ValueError):
                module.stages(optional, mode=mode)

    def test_resume_reboot_requires_preconditions_and_changed_boot(self):
        with self.assertRaisesRegex(ValueError, "precondition"):
            module.arm_reboot(self.state, self.identity)
        module.complete_stage(self.state, "setup")
        module.complete_stage(self.state, "a-old-before")
        module.arm_reboot(self.state, self.identity)
        module.atomic_json(self.root / "session.json", self.state)
        resumed = json.loads((self.root / "session.json").read_text())
        self.assertEqual(module.next_action(resumed), "reboot")
        with self.assertRaisesRegex(ValueError, "boot"):
            module.resume_reboot(resumed, self.identity)
        module.resume_reboot(resumed, dict(self.identity, boot="boot-two"))
        self.assertEqual(module.next_action(resumed), "a-old-after")

    def test_same_disk_state_and_host_required(self):
        for field in ("disk", "host", "machine", "root_inode", "state_inode", "token"):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, "changed|missing"):
                module.verify_identity(self.state, dict(self.identity, **{field: "other"}))
        module.verify_identity(self.state, dict(self.identity, boot="new-boot"))

    def test_cleanup_manifest_refuses_external_paths(self):
        allowed = self.root / "private"
        allowed.mkdir()
        outside = self.root / "unrelated"
        outside.write_text("keep")
        with self.assertRaisesRegex(ValueError, "outside"):
            module.validate_manifest(allowed, [{"kind": "path", "path": str(outside)}])
        module.validate_manifest(allowed, [{"kind": "path", "path": str(allowed / "envs")}])
        self.assertEqual(outside.read_text(), "keep")

    def test_unfinished_command_is_not_repeated(self):
        (self.root / "plain-start.pending").write_text("admitted")
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            module.capture_status(self.root, "plain-start")
        (self.root / "plain-start.exit").write_text("1\n")
        self.assertEqual(module.capture_status(self.root, "plain-start"), 1)

    def test_snapshot_covers_metadata_contents_and_symlinks(self):
        path = self.root / "state"
        path.mkdir()
        (path / "store").write_text("before")
        before = module.snapshot(path)
        self.assertEqual(before, module.snapshot(path))
        (path / "store").write_text("after")
        self.assertNotEqual(before, module.snapshot(path))
        (path / "link").symlink_to("store")
        self.assertEqual(module.snapshot(path)["link"]["link"], "store")

    def test_optional_last_and_cleanup_always_separate(self):
        self.assertEqual(module.stages(False)[-1], "c")
        self.assertEqual(module.stages(True)[-1], "d")
        self.assertLess(module.stages(True).index("b"), module.stages(True).index("c"))

    def test_optional_adoption_does_not_gate_core(self):
        self.assertNotIn("a-adopt-before", module.stages(False))
        self.assertEqual(module.stages(False, True)[5:7], ["a-adopt-before", "a-adopt-after"])

    def test_reboot_intent_is_not_overwritten_on_reconnect(self):
        module.complete_stage(self.state, "setup")
        module.complete_stage(self.state, "a-old-before")
        self.assertTrue(module.arm_reboot(self.state, self.identity))
        self.assertFalse(module.arm_reboot(self.state, dict(self.identity, boot="boot-two")))
        self.assertEqual(self.state["pending_reboot"]["boot"], "boot-one")

    def test_ready_uses_observed_state_not_historical_operation(self):
        self.assertTrue(module.state_matches({"observed_state": "ready", "ready_instances": 1}, "ready"))
        self.assertFalse(module.state_matches({"observed_state": "failed", "ready_instances": 0,
                                               "latest_operation": {"state": "ready"}}, "ready"))
        self.assertTrue(module.state_matches({"observed_state": "parked"}, "parked"))

    def test_installation_failure_survives_removal_with_redacted_log_and_journal(self):
        operation = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
        job = self.root / "d/home/data/capyctl/engine-installs" / operation
        job.mkdir(parents=True)
        python = str(self.root / "envs/tools/bin/python3")
        pip = [str(job / "venv/bin/python"), "-m", "pip", "--isolated", "install", "sglang==0.5.21"]
        (job / "job.json").write_text(json.dumps({"state": "failed", "error": "command_failed: exit status: 1"}))
        (job / "plan.json").write_text(json.dumps({"host": {"python": {"executable": python}},
            "spec": {"python": {"version": "3.12.12"}}, "invocations": [{"argv": pip}]}))
        (job / "receipt.incomplete.json").write_text(json.dumps({"toolchain": {"python": "3.12.12"}}))
        (job / "build.log").write_text(f"{self.root}/private\napi_key=fake-secret\nERROR: No matching distribution found for cuda-tile==1.6.0rc5\n")
        (job / "credentials.json").write_text("must not export")
        diagnostic = module.install_evidence(self.root, operation)
        self.assertIn("-m pip", diagnostic["failing_command"])
        self.assertEqual(diagnostic["command_basis"], "inferred from pip resolution output")
        self.assertEqual(diagnostic["exit_status"], 1)
        shutil.rmtree(job)
        module.export(self.root)
        saved = self.root / "export/install-jobs" / operation
        self.assertIn("No matching distribution", (saved / "build.log").read_text())
        self.assertIn("exit status: 1", (saved / "job.json").read_text())
        combined = "".join(path.read_text() for path in saved.iterdir())
        self.assertNotIn(str(self.root), combined)
        self.assertNotIn("fake-secret", combined)
        self.assertFalse((saved / "credentials.json").exists())

    def test_installation_diagnostic_never_guesses_a_command_from_the_plan_alone(self):
        operation = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
        job = self.root / "d/home/data/capyctl/engine-installs" / operation
        job.mkdir(parents=True)
        (job / "job.json").write_text('{"state":"failed","error":"command_failed: exit status: 2"}')
        (job / "plan.json").write_text('{"invocations":[{"argv":["python","-m","venv","venv"]}]}')
        diagnostic = module.install_evidence(self.root, operation)
        self.assertIsNone(diagnostic["failing_command"])
        self.assertIn("not recorded", diagnostic["summary"])
        self.assertEqual(diagnostic["command_candidates"], [["python", "-m", "venv", "venv"]])

    def test_installation_evidence_refuses_a_job_symlink_outside_the_session(self):
        operation = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
        parent = self.root / "d/home/data/capyctl/engine-installs"
        parent.mkdir(parents=True)
        with tempfile.TemporaryDirectory() as external:
            (parent / operation).symlink_to(external, target_is_directory=True)
            with self.assertRaisesRegex(ValueError, "outside|symlink"):
                module.install_evidence(self.root, operation)

    def test_export_captures_job_logs_even_without_a_terminal_worker_row(self):
        operation = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
        job = self.root / "d/home/data/capyctl/engine-installs" / operation
        job.mkdir(parents=True)
        (self.root / "d/operations").write_text(operation + "\n")
        (job / "job.json").write_text('{"state":"cancelled","charged":false,"error":"cancelled"}')
        (job / "build.log").write_text("last installer output\n")
        module.export(self.root)
        saved = self.root / "export/install-jobs" / operation
        self.assertEqual((saved / "build.log").read_text(), "last installer output\n")
        self.assertEqual(json.loads((saved / "job.json").read_text())["state"], "cancelled")

    def test_ensurepip_failure_is_not_misattributed_to_the_later_package_install(self):
        operation = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
        job = self.root / "d/home/data/capyctl/engine-installs" / operation
        job.mkdir(parents=True)
        (job / "job.json").write_text('{"state":"failed","error":"command_failed: exit status: 1"}')
        (job / "receipt.incomplete.json").write_text('{"toolchain":{"python":"3.12.12"}}')
        (job / "plan.json").write_text(json.dumps({"invocations": [
            {"argv": ["python", "-B", "-m", "venv", "venv"]},
            {"argv": ["python", "-m", "pip", "install", "sglang==0.5.21"]}]}))
        (job / "build.log").write_text("ERROR: No matching distribution found for pip\nError: ensurepip returned non-zero exit status 1\n")
        diagnostic = module.install_evidence(self.root, operation)
        self.assertIn("-m venv", diagnostic["failing_command"])
        self.assertNotIn("-m pip", diagnostic["failing_command"])

    def test_atomic_journal_replacement_with_the_same_timestamp_is_not_exported_stale(self):
        operation = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
        job = self.root / "d/home/data/capyctl/engine-installs" / operation
        job.mkdir(parents=True)
        (self.root / "d/operations").write_text(operation + "\n")
        journal = job / "job.json"
        journal.write_text('{"state":"failed","error":"command_failed: exit status: 1"}')
        source_time = journal.stat()
        module.export(self.root)
        saved = self.root / "results/install-jobs" / operation / "job.json"
        saved_time = saved.stat()
        replacement = job / "job.next"
        replacement.write_text('{"state":"failed","error":"command_failed: exit status: 2"}')
        os.utime(replacement, ns=(source_time.st_atime_ns, source_time.st_mtime_ns))
        replacement.replace(journal)
        module.install_evidence(self.root, operation)
        # Model a filesystem whose timestamp resolution cannot separate writes.
        os.utime(saved, ns=(saved_time.st_atime_ns, saved_time.st_mtime_ns))
        module.export(self.root)
        exported = self.root / "export/install-jobs" / operation / "job.json"
        self.assertEqual(json.loads(exported.read_text())["error"], "command_failed: exit status: 2")

    def test_redaction_hides_list_and_scalar_keys(self):
        text = "api_key=['private-one'], admin_token='private-two', engine_key=private-three"
        cleaned = module.redact(text)
        for secret in ("private-one", "private-two", "private-three"):
            self.assertNotIn(secret, cleaned)

    def test_export_is_allowlisted_redacted_and_incremental(self):
        results = self.root / "results"
        results.mkdir()
        (self.root / "session.json").write_text(json.dumps(self.state))
        (self.root / "created.json").write_text("[]")
        (results / "engine.log").write_text("api_key=['private-value']\nplacement_failed\n")
        (results / "private.sqlite3").write_bytes(b"not evidence")
        hidden = self.root / "d/home/data/environment"
        hidden.mkdir(parents=True)
        (hidden / "credentials.json").write_text('{"secret":"private-value"}')
        module.export(self.root)
        target = self.root / "export/engine.log"
        first_mtime = target.stat().st_mtime_ns
        self.assertNotIn("private-value", target.read_text())
        self.assertIn("placement_failed", target.read_text())
        self.assertFalse((self.root / "export/private.sqlite3").exists())
        self.assertFalse((self.root / "export/cleanup-manifests/d/home").exists())
        module.export(self.root)
        self.assertEqual(first_mtime, target.stat().st_mtime_ns)
        (results / "engine.log").write_text("placement_digest_mismatch\n")
        module.export(self.root)
        self.assertEqual(target.read_text(), "placement_digest_mismatch\n")

    def test_export_retains_redacted_harness_streams_after_client_cleanup(self):
        evidence = self.root / "results/capyctl-omp-evidence-example"
        evidence.mkdir(parents=True)
        (evidence / "prompt.stdout").write_text("challenge-answer\n")
        (evidence / "prompt.stderr").write_text("api_key=private-value\nHTTP 400: unsupported store\n")
        (evidence / "prompt.exit").write_text("1\n")
        module.export(self.root)
        saved = self.root / "export/capyctl-omp-evidence-example"
        self.assertEqual((saved / "prompt.stdout").read_text(), "challenge-answer\n")
        diagnostic = (saved / "prompt.stderr").read_text()
        self.assertIn("HTTP 400: unsupported store", diagnostic)
        self.assertNotIn("private-value", diagnostic)
        self.assertEqual((saved / "prompt.exit").read_text(), "1\n")

    def test_masked_reboot_trial_is_invalid_not_observed(self):
        (self.root / "results").mkdir()
        (self.root / "session.json").write_text(json.dumps(self.state))
        module.record(self.root, "a-old-trial", "A", "invalid", "MASKED: accepted revision changed")
        row = json.loads((self.root / "results/ledger.jsonl").read_text())
        self.assertEqual(row["verdict"], "invalid")
        self.assertIn("MASKED", row["reason"])
        self.assertFalse(row["qualification"])

    def test_cd_continuation_never_claims_prior_a_or_b(self):
        state = module.new_state(self.identity, "0.2.1", False, 8400, mode="continuation-cd")
        self.assertIn("Separate session and machine", state["session_scope"])
        self.assertEqual(state["mode"], "continuation-cd")
        self.assertEqual(state["completed"], [])
        self.assertEqual(module.next_action(state), "setup")
        module.complete_stage(state, "setup")
        self.assertEqual(module.next_action(state), "c")
        with self.assertRaisesRegex(ValueError, "order"):
            module.complete_stage(state, "b")
        module.complete_stage(state, "c")
        self.assertEqual(module.next_action(state), "done")
        self.assertEqual(state["completed"], ["setup", "c"])

    def test_cd_continuation_keeps_optional_d_last_without_reboots(self):
        self.assertEqual(module.stages(True, mode="continuation-cd"), ["setup", "c", "d"])
        with self.assertRaisesRegex(ValueError, "adoption"):
            module.stages(True, True, "continuation-cd")
        with self.assertRaisesRegex(ValueError, "unknown session mode"):
            module.stages(False, mode="unrecognized")

    def test_d_only_continuation_runs_no_earlier_stages(self):
        state = module.new_state(self.identity, "0.2.1", True, 5400, mode="continuation-d")
        self.assertIn("earlier A/B/C evidence is not included", state["session_scope"])
        self.assertEqual(module.next_action(state), "setup")
        module.complete_stage(state, "setup")
        self.assertEqual(module.next_action(state), "d")
        with self.assertRaisesRegex(ValueError, "order"):
            module.complete_stage(state, "c")
        module.complete_stage(state, "d")
        self.assertEqual(module.next_action(state), "done")
        self.assertEqual(state["completed"], ["setup", "d"])
        with self.assertRaisesRegex(ValueError, "requires the installer"):
            module.stages(False, mode="continuation-d")

    def test_idle_keeps_real_progress_when_a_cache_file_disappears(self):
        progress = self.root / "progress"
        progress.write_text("download")
        os.utime(progress, (1000, 1000))
        original = Path.stat
        def stat(path, *args, **kwargs):
            if path.name == "vanished":
                raise FileNotFoundError(path)
            return original(path, *args, **kwargs)
        with patch.object(module.os, "walk", return_value=[(str(self.root), [], ["vanished", "progress"])]), \
             patch.object(Path, "stat", stat), patch.object(module.time, "time", return_value=1100):
            self.assertEqual(module.idle_seconds(self.root), 100)

    def test_idle_ignores_collection_and_symlink_targets_outside_the_root(self):
        progress = self.root / "progress"
        progress.write_text("download")
        os.utime(progress, (1000, 1000))
        (self.root / "export").mkdir()
        (self.root / "export/copied").write_text("new")
        (self.root / "export-cache.json.partial").write_text("{}")
        (self.root / "link").symlink_to("/proc/self/stat")
        with patch.object(module.time, "time", return_value=1100):
            self.assertEqual(module.idle_seconds(self.root), 100)
        progress.unlink()
        self.assertEqual(module.idle_seconds(self.root), 0)


if __name__ == "__main__":
    unittest.main()
