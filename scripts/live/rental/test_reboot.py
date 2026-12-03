#!/usr/bin/env python3
"""Offline reboot guards: sampled run3 facts, fake clocks, no GPU access."""
from contextlib import closing
import copy
import json
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import reboot

GPU = "0, GPU-redacted, 00000000:01:00.0, NVIDIA A100-SXM4-80GB, 81559, 480, 81079\n"
# Minimal sanitized run3 samples: deployment inspect and host.session.domains.
OLD_BEFORE = {
    "revision": "1", "effective_fingerprint": "4b60d45d816d13b0bc73d9a0e3755c4e7aa3aec55c9073725610a70b79d7e827",
    "desired_state": "stopped", "observed_state": "stopped",
}
OLD_AFTER = {
    "revision": "2", "effective_fingerprint": "a2ddbc7654d9a4996f3c88495a526a68b79ab4bb72d8264f7627c5521586095d",
    "desired_state": "ready", "observed_state": "ready",
}
NEW_BEFORE = {
    "revision": "4", "effective_fingerprint": "3f594cdcc2fa890ded0fbd4e42d638a116f0c01fdc3332d2ad121951b4b81109",
    "desired_state": "stopped", "observed_state": "stopped",
}
NEW_AFTER = dict(NEW_BEFORE, desired_state="ready", observed_state="ready")
OLD_DOMAINS = [
    {"domain_id": "gpu0", "kind": "device", "capacity_bytes": 85520809984, "available_bytes": 85017493504},
    {"domain_id": "system", "kind": "host", "capacity_bytes": 253341515776, "available_bytes": 248020324352},
]
MASKED_DOMAINS = [
    {"domain_id": "unified", "kind": "host", "capacity_bytes": 253341511680, "available_bytes": 245601644544},
]
NEW_DOMAINS = [
    {"domain_id": "gpu0", "kind": "device", "capacity_bytes": 85520809984, "available_bytes": 85017493504},
    {"domain_id": "system", "kind": "host", "capacity_bytes": 253341511680, "available_bytes": 249319526400},
]
OLD_ROLE = '\n'.join((
    '{"level":"warning","message":"this machine\'s memory shape changed, so the resource policy capyctl generated for it was replaced (revision 2): domains [gpu0, system] are now [unified]"}',
    '{"level":"warning","message":"re-sized for this machine\'s resource policy: rental-a"}',
))
NEW_ROLE = '{"ready":true,"role":"standalone","state_dir":"/home/me/state","version":"0.2.1"}'


def snapshot(inspect, domains):
    host = {"host_id": "host-redacted", "session": {"domains": domains}}
    return reboot.snapshot(inspect, {"hosts": [host]}, [host], {"revision": inspect["revision"], "device_inventory_digest": "sha256:inventory-redacted"})


class Clock:
    def __init__(self):
        self.now = 10.0

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


class Telemetry(unittest.TestCase):
    def test_query_is_absolute_cleared_and_bounded(self):
        result = subprocess.CompletedProcess([], 0, GPU, "")
        with patch.object(reboot.subprocess, "run", return_value=result) as run:
            value = reboot.query_gpu("/usr/bin/nvidia-smi", timeout=2.5)
        args, kwargs = run.call_args
        self.assertEqual(args[0], ["/usr/bin/nvidia-smi", reboot.QUERY, "--format=csv,noheader,nounits"])
        self.assertEqual(kwargs["env"], {})
        self.assertEqual(kwargs["timeout"], 2.5)
        self.assertEqual(value[0]["total_mib"], 81559)

    def test_driver_reserved_memory_is_accepted(self):
        value = reboot.parse_gpu(GPU.replace("480", "0"))
        self.assertEqual(value[0]["total_mib"], 81559)

    def test_bad_or_inconsistent_metrics_never_pass(self):
        for text in ("", GPU.replace("81559", "[N/A]"), GPU.replace("480", "-1"),
                     GPU.replace("81079", "90000"), GPU + GPU, GPU.replace("GPU-redacted", "")):
            with self.subTest(text=text), self.assertRaises(ValueError):
                reboot.parse_gpu(text)

    def barrier(self, outcomes, bound=180):
        clock = Clock()
        calls = []
        def query(program, timeout):
            calls.append((program, timeout))
            value = outcomes.pop(0) if len(outcomes) > 1 else outcomes[0]
            clock.now += 0.1
            if isinstance(value, Exception):
                raise value
            return reboot.parse_gpu(value)
        with patch.object(reboot.time, "monotonic", side_effect=clock.monotonic), \
             patch.object(reboot.time, "sleep", side_effect=clock.sleep), \
             patch.object(reboot, "query_gpu", side_effect=query):
            value = reboot.wait_gpu("/usr/bin/nvidia-smi", reboot.parse_gpu(GPU), 10.0, bound)
        return value, calls

    def test_early_failure_then_three_successes_same_identity(self):
        value, calls = self.barrier([ValueError("driver not ready"), GPU, GPU, GPU])
        self.assertTrue(value["ready"])
        self.assertEqual(value["consecutive_successes"], 3)
        self.assertEqual(len(calls), 4)
        self.assertGreater(value["seconds_after_ssh"], 3)
        self.assertTrue(all(0 < timeout <= 3 for _, timeout in calls))

    def test_changed_card_never_passes(self):
        for old, new in (("0, GPU-", "1, GPU-"), ("GPU-redacted", "GPU-other"),
                         ("01:00.0", "02:00.0"), ("NVIDIA A100", "NVIDIA H100"),
                         ("81559, 480, 81079", "81560, 480, 81080")):
            with self.subTest(field=old):
                value, _ = self.barrier([GPU.replace(old, new)], bound=5)
                self.assertFalse(value["ready"])
                self.assertIn("identity", value["attempts"][0]["error"])

    def test_failure_resets_consecutive_successes(self):
        value, calls = self.barrier([GPU, GPU, ValueError("not ready"), GPU, GPU, GPU])
        self.assertTrue(value["ready"])
        self.assertEqual(len(calls), 6)

    def test_timeout_and_slow_success_are_not_readiness(self):
        value, _ = self.barrier([subprocess.TimeoutExpired("nvidia-smi", 3)], bound=5)
        self.assertFalse(value["ready"])
        clock = Clock()
        def slow(*args, **kwargs):
            clock.now += 3
            return reboot.parse_gpu(GPU)
        with patch.object(reboot.time, "monotonic", side_effect=clock.monotonic), \
             patch.object(reboot.time, "sleep", side_effect=clock.sleep), \
             patch.object(reboot, "query_gpu", side_effect=slow):
            value = reboot.wait_gpu("/usr/bin/nvidia-smi", reboot.parse_gpu(GPU), 10, 5)
        self.assertFalse(value["ready"])
        self.assertIn("slow", value["attempts"][0]["error"])

    def test_ssh_timestamp_is_boot_keyed_and_preserves_first(self):
        with tempfile.TemporaryDirectory() as root, patch.object(reboot, "boot_id", return_value="boot-redacted"):
            first = reboot.ssh_ready(root)
            with patch.object(reboot.time, "monotonic", return_value=999999):
                second = reboot.ssh_ready(root)
            self.assertEqual(first, second)
            self.assertTrue((Path(root) / "ssh-ready-boot-redacted.json").is_file())


class Guard(unittest.TestCase):
    def test_sampled_old_ready_was_masked_not_valid_issue302(self):
        result = reboot.compare(snapshot(OLD_BEFORE, OLD_DOMAINS), snapshot(OLD_AFTER, MASKED_DOMAINS), OLD_ROLE)
        self.assertFalse(result["valid"])
        self.assertFalse(result["memorydomains_same"])
        self.assertFalse(result["accepted_revision_same"])
        self.assertFalse(result["effective_fingerprint_same"])
        self.assertEqual(len(result["masking_warnings"]), 2)

    def test_sampled_fixed_half_preserved_revision_fingerprint_domains(self):
        result = reboot.compare(snapshot(NEW_BEFORE, NEW_DOMAINS), snapshot(NEW_AFTER, NEW_DOMAINS), NEW_ROLE)
        self.assertTrue(result["valid"])
        self.assertTrue(result["memorydomains_same"])

    def test_old_and_new_unchanged_guards_are_valid(self):
        for inspect, domains in ((OLD_BEFORE, OLD_DOMAINS), (NEW_BEFORE, NEW_DOMAINS)):
            with self.subTest(revision=inspect["revision"]):
                value = snapshot(inspect, domains)
                self.assertTrue(reboot.compare(value, value, NEW_ROLE)["valid"])

    def test_each_masking_signal_independently_invalidates_both_halves(self):
        for inspect, domains in ((OLD_BEFORE, OLD_DOMAINS), (NEW_BEFORE, NEW_DOMAINS)):
            before = snapshot(inspect, domains)
            for key in ("accepted_revision", "effective_fingerprint", "device_inventory_digest"):
                after = copy.deepcopy(before)
                after[key] = "changed"
                with self.subTest(revision=inspect["revision"], key=key):
                    self.assertFalse(reboot.compare(before, after, NEW_ROLE)["valid"])
            for log in (OLD_ROLE.splitlines()[0], OLD_ROLE.splitlines()[1]):
                self.assertFalse(reboot.compare(before, before, log)["valid"])
            self.assertFalse(reboot.compare(before, snapshot(inspect, MASKED_DOMAINS), NEW_ROLE)["valid"])

    def test_availability_and_observation_time_do_not_change_domain_shape(self):
        domains = copy.deepcopy(NEW_DOMAINS)
        domains[0]["available_bytes"] = 78158757888
        domains[0]["observed_at_unix_ms"] = 1796338125161
        result = reboot.compare(snapshot(NEW_BEFORE, NEW_DOMAINS), snapshot(NEW_AFTER, domains), NEW_ROLE)
        self.assertTrue(result["valid"])

    def test_inventory_requires_both_gpu0_and_system_even_when_unchanged(self):
        for domains in (MASKED_DOMAINS, NEW_DOMAINS[:1], NEW_DOMAINS[1:]):
            value = snapshot(NEW_BEFORE, domains)
            self.assertFalse(reboot.compare(value, value, NEW_ROLE)["valid"])
        wrong_kind = copy.deepcopy(NEW_DOMAINS)
        wrong_kind[0]["kind"] = "host"
        value = snapshot(NEW_BEFORE, wrong_kind)
        self.assertFalse(reboot.compare(value, value, NEW_ROLE)["valid"])

    def test_small_host_capacity_drift_is_not_a_memory_shape_change(self):
        changed = copy.deepcopy(NEW_DOMAINS)
        changed[1]["capacity_bytes"] += 4096
        self.assertTrue(reboot.compare(snapshot(NEW_BEFORE, NEW_DOMAINS),
                                       snapshot(NEW_BEFORE, changed), NEW_ROLE)["valid"])

    def test_host_inspect_and_host_list_must_agree(self):
        with self.assertRaises(ValueError):
            reboot.snapshot(NEW_BEFORE, {"hosts": [{"host_id": "host-redacted", "session": {"domains": NEW_DOMAINS}}]},
                            [{"host_id": "host-redacted", "session": {"domains": MASKED_DOMAINS}}],
                            {"revision": "4", "device_inventory_digest": "sha256:redacted"})

    def test_readonly_digest_sees_active_wal_and_never_rewrites_database(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "srv.sqlite3"
            with closing(sqlite3.connect(path)) as conn:
                conn.execute("PRAGMA journal_mode=WAL")
                conn.execute("CREATE TABLE deployments(id TEXT, name TEXT, revision INTEGER)")
                conn.execute("CREATE TABLE effective_revisions(deployment_id TEXT, revision INTEGER, effective_json TEXT)")
                conn.execute("INSERT INTO deployments VALUES ('redacted','rental-a',4)")
                conn.execute("INSERT INTO effective_revisions VALUES ('redacted',4,?)", (json.dumps({"host": {"device_inventory_digest": "sha256:redacted"}}),))
                conn.commit()
                before = {p.name: p.read_bytes() for p in path.parent.iterdir() if not p.name.endswith("-shm")}
                value = reboot.stored_configuration(path)
                self.assertEqual(value, {"revision": "4", "device_inventory_digest": "sha256:redacted"})
                # SQLite may update reader marks in shared memory; database/WAL stay untouched.
                self.assertEqual(before, {p.name: p.read_bytes() for p in path.parent.iterdir() if not p.name.endswith("-shm")})

    def test_only_new_role_log_is_used(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            (root / "role-old.log").write_text(OLD_ROLE)
            before = reboot.role_logs(root)
            (root / "role-current.log").write_text(NEW_ROLE)
            self.assertEqual(reboot.current_role_log(root, before), NEW_ROLE)
            (root / "role-other.log").write_text(NEW_ROLE)
            with self.assertRaises(ValueError):
                reboot.current_role_log(root, before)


class EvidenceWorkflow(unittest.TestCase):
    def test_both_halves_capture_stopped_baseline_and_guard_before_start(self):
        for half, inspect, shape in (("old", OLD_BEFORE, OLD_DOMAINS), ("new", NEW_BEFORE, NEW_DOMAINS)):
            for change in ("none", "warning", "revision", "fingerprint", "domains", "digest", "running"):
                with self.subTest(half=half, change=change), tempfile.TemporaryDirectory() as temporary:
                    root = Path(temporary)
                    evidence = root / "results"
                    evidence.mkdir()
                    state = root / "state"
                    (state / "server").mkdir(parents=True)
                    database = state / "server/srv.sqlite3"
                    with closing(sqlite3.connect(database)) as connection:
                        connection.execute("CREATE TABLE deployments(id TEXT, name TEXT, revision INTEGER)")
                        connection.execute("CREATE TABLE effective_revisions(deployment_id TEXT, revision INTEGER, effective_json TEXT)")
                        connection.commit()
                    def store(revision, digest="sha256:inventory-redacted"):
                        with closing(sqlite3.connect(database)) as connection:
                            connection.execute("DELETE FROM deployments")
                            connection.execute("DELETE FROM effective_revisions")
                            connection.execute("INSERT INTO deployments VALUES ('redacted','rental-a',?)", (int(revision),))
                            connection.execute("INSERT INTO effective_revisions VALUES ('redacted',?,?)",
                                               (int(revision), json.dumps({"host": {"device_inventory_digest": digest}})))
                            connection.commit()
                    def files(label, deployment, memory, suffix="-inspect.json"):
                        host = {"host_id": "host-redacted", "session": {"domains": memory}}
                        reboot.save(evidence / (label + suffix), deployment)
                        reboot.save(evidence / (label + "-hosts.json"), {"hosts": [host]})
                        reboot.save(evidence / (label + "-host-1.json"), host)
                    def query(program, timeout=3, raw_path=None):
                        if raw_path:
                            Path(raw_path).write_text(GPU)
                        return reboot.parse_gpu(GPU)
                    store(inspect["revision"])
                    files("stopped", inspect, shape)
                    (evidence / "role-prior.log").write_text(OLD_ROLE)
                    original = database.read_bytes()
                    with patch.object(reboot, "boot_id", return_value="boot-before"), \
                         patch.object(reboot, "gpu_program", return_value="/usr/bin/nvidia-smi"), \
                         patch.object(reboot, "query_gpu", side_effect=query):
                        reboot.baseline(evidence, state, half, "stopped")
                        with self.assertRaises(ValueError):
                            reboot.barrier(evidence, half)
                    self.assertEqual(original, database.read_bytes())
                    self.assertEqual((evidence / f"a-{half}-preboot-gpu.out").read_text(), GPU)
                    after = copy.deepcopy(inspect)
                    if change == "revision":
                        after["revision"] = str(int(after["revision"]) + 1)
                    if change == "fingerprint":
                        after["effective_fingerprint"] = "changed"
                    if change == "running":
                        after["observed_state"] = "ready"
                    store(after["revision"], "sha256:changed" if change == "digest" else "sha256:inventory-redacted")
                    files(f"a-{half}-prestart", after, MASKED_DOMAINS if change == "domains" else shape, "-inspect.out")
                    with patch.object(reboot, "boot_id", return_value="boot-after"):
                        with self.assertRaises(FileNotFoundError):
                            reboot.barrier(evidence, half)
                        reboot.ssh_ready(evidence)
                        with patch.object(reboot, "wait_gpu", return_value={"ready": True, "seconds_after_ssh": 2.1}):
                            self.assertTrue(reboot.barrier(evidence, half))
                        (evidence / "role-current.log").write_text(OLD_ROLE if change == "warning" else NEW_ROLE)
                        self.assertEqual(reboot.guard(evidence, state, half), change == "none")
                    result = json.loads((evidence / f"a-{half}-guard.json").read_text())
                    self.assertEqual(result["valid"], change == "none")
                    self.assertEqual((evidence / f"a-{half}-prestart-role.log").read_text(),
                                     OLD_ROLE if change == "warning" else NEW_ROLE)
                    self.assertEqual(json.loads((evidence / f"a-{half}-preboot-stored.json").read_text()),
                                     {"revision": inspect["revision"], "device_inventory_digest": "sha256:inventory-redacted"})
                    self.assertEqual(json.loads((evidence / f"a-{half}-postrole-stored.json").read_text()),
                                     {"revision": after["revision"], "device_inventory_digest": "sha256:changed" if change == "digest" else "sha256:inventory-redacted"})
                    # An interrupted retry must not reuse a previous valid guard row.
                    with patch.object(reboot, "boot_id", return_value="wrong-boot"), self.assertRaises(ValueError):
                        reboot.guard(evidence, state, half)
                    self.assertFalse(json.loads((evidence / f"a-{half}-guard.json").read_text())["valid"])


class Stages(unittest.TestCase):
    def test_barrier_precedes_role_and_guard_precedes_plain_start(self):
        script = Path(__file__).with_name("ab.sh")
        for half in ("old", "new"):
            for failure in ("none", "barrier", "guard"):
                body = '''
source "$1"
OLD_BIN=old NEW_BIN=new
role_up() { echo role; }
role_down() { :; }
ab_old_attempt() { echo start; }
ab_start() { echo start; }
ab_stop() { :; }
chat() { :; }
record() { :; }
capture() { return 1; }
ab_reboot_barrier() { echo barrier; [ "$failure" != barrier ]; }
ab_reboot_guard() { echo guard; [ "$failure" != guard ]; }
failure=$3
stage_a_${2}_after
'''
                result = subprocess.run(["bash", "-u", "-c", body, "bash", str(script), half, failure], text=True, capture_output=True)
                lines = result.stdout.splitlines()
                with self.subTest(half=half, failure=failure):
                    self.assertEqual(lines[0], "barrier", result.stderr)
                    if failure == "barrier":
                        self.assertEqual(lines, ["barrier"])
                    else:
                        self.assertEqual(lines[:3], ["barrier", "role", "guard"])
                        self.assertEqual("start" in lines, failure == "none")


if __name__ == "__main__":
    unittest.main()
