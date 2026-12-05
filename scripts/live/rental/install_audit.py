#!/usr/bin/env python3
"""Check installer previews/refusals on a private role; optionally start/cancel jobs, never an engine."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import shutil
import socket
import subprocess
import sys
import tempfile
import time

from session import redact


def process_start(pid):
    return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()


def stop_child(child, start):
    """Only signal the unreaped child we started, with unchanged parent/start time."""
    for method, seconds in ((child.terminate, 20), (child.kill, 5)):
        if child.poll() is not None:
            return
        fields = process_start(child.pid)
        if child.pid <= 1 or fields[19] != start or int(fields[1]) != os.getpid():
            raise RuntimeError("local role process identity changed; refusing to signal")
        method()
        try:
            child.wait(timeout=seconds)
            return
        except subprocess.TimeoutExpired:
            continue
    raise RuntimeError("local role did not exit")


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def audit(binary, python, exercise_jobs=False, audit_memory=None):
    binary = Path(binary).resolve()
    source_commit = binary.with_name("source-commit").read_text().strip()
    version = subprocess.check_output([python, "-c", "import platform; print(platform.python_version())"], text=True).strip()
    cache = Path.home() / ".cache/capyctl-agent-tmp"
    cache.mkdir(mode=0o700, parents=True, exist_ok=True)
    rows = []
    with tempfile.TemporaryDirectory(prefix="rental-installer-audit-", dir=cache) as temporary:
        root = Path(temporary)
        home = root / "home"
        home.mkdir(mode=0o700)
        env = {"PATH": os.environ["PATH"], "HOME": str(home), "TMPDIR": str(root / "tmp"),
               "PYTHONDONTWRITEBYTECODE": "1", "CUDA_VISIBLE_DEVICES": "",
               "CAPYCTL_INSTALL_PYTHON_EXECUTABLE": str(Path(python).absolute()),
               "CAPYCTL_INSTALL_PYTHON_VERSION": version}
        (root / "tmp").mkdir()
        for key, leaf in (("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"),
                          ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache"), ("XDG_RUNTIME_DIR", "run")):
            env[key] = str(home / leaf)
            (home / leaf).mkdir(mode=0o700)
        config = root / "role.yaml"
        role_config = "schema_version: 1\nkind: standalone\nname: rental-check\nhost:\n  lmcache: auto\n"
        if audit_memory is not None:
            # This role cannot build jobs. Its reserve must not make a protocol
            # check depend on unrelated workstation test pressure.
            role_config += "  resource_policy:\n    memory:\n      system:\n        free_reserve: 0MiB\n"
        config.write_text(role_config)
        base = [str(binary), "--config", str(config), "--state-dir", str(root / "state")]
        source_description = Path(__file__).with_name("install-description.json").read_bytes()
        spec = json.loads(source_description)
        declared_python = spec["python"]["version"]
        # No interpreter facts are invented: this checks the protocol using the
        # actual local interpreter, not qualification of the rental's Python.
        spec["python"]["version"] = version
        if audit_memory is not None:
            spec["build"]["limits"]["memory"] = audit_memory
        description, strict, changed = (root / name for name in ("description.json", "strict.json", "changed.json"))
        effective_description = source_description if declared_python == version and audit_memory is None else json.dumps(spec).encode()
        description.write_bytes(effective_description)
        spec["install"]["mode"] = "strict"
        strict.write_text(json.dumps(spec))
        spec["install"]["mode"] = "standard"
        spec["build"]["env"]["OMP_NUM_THREADS"] = "1"
        changed.write_text(json.dumps(spec))

        def clean(text):
            text = redact(text, [str(root), str(Path.home())], [socket.gethostname()])
            return re.sub(r"\b[0-9A-HJKMNP-TV-Z]{26}\b", "<operation>", text)

        def invoke(label, argv):
            result = subprocess.run(base + argv, env=env, text=True, capture_output=True,
                                    stdin=subprocess.DEVNULL, timeout=20)
            value = None
            for text in (result.stdout, result.stderr):
                try:
                    value = json.loads(text)
                    break
                except ValueError:
                    continue
            rows.append({"id": label, "argv": [clean(arg) for arg in argv], "exit": result.returncode,
                         "stdout": clean(result.stdout), "stderr": clean(result.stderr)})
            return result, value

        def cancel_job(operation, label):
            invoke(label + "-cancel", ["engine", "install", "cancel", operation, "--format", "json"])
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                _, status = invoke(label + "-settled", ["engine", "install", "status", operation, "--format", "json"])
                if isinstance(status, dict) and status.get("state") in ("cancelled", "failed", "installed", "abandoned"):
                    return status
                time.sleep(.25)
            raise RuntimeError("local installation did not settle after cancellation")

        def stop_role_members(role, started):
            # The role owns a new session. Every member is one of its descendants;
            # never signal a recorded pid, another session or a reused process.
            if role.poll() is not None:
                return
            if role.pid <= 1 or process_start(role.pid)[19] != started or os.getsid(role.pid) != role.pid:
                raise RuntimeError("local role session identity changed; refusing cleanup")
            for sig in (signal.SIGTERM, signal.SIGKILL):
                for entry in Path("/proc").iterdir():
                    if not entry.name.isdigit():
                        continue
                    pid = int(entry.name)
                    if pid <= 1 or pid in (role.pid, os.getpid()):
                        continue
                    try:
                        fields = process_start(pid)
                        if os.getsid(pid) != role.pid or entry.stat().st_uid != os.geteuid():
                            continue
                        # Same process immediately before the individual signal.
                        if process_start(pid)[19] == fields[19] and os.getsid(pid) == role.pid:
                            os.kill(pid, sig)
                    except (FileNotFoundError, ProcessLookupError):
                        continue
                time.sleep(.1)

        with binary.open("rb") as stream:
            binary_sha256 = hashlib.file_digest(stream, "sha256").hexdigest()
        report = {"ready": False, "reason": "audit did not reach confirmation checking",
                  "jobs_exercised": exercise_jobs, "source_commit": source_commit,
                  "audit_memory_override": audit_memory,
                  "audit_system_free_reserve": "0MiB" if audit_memory is not None else None,
                  "description_sha256": hashlib.sha256(source_description).hexdigest(),
                  "effective_description_sha256": hashlib.sha256(effective_description).hexdigest(),
                  "python": version, "binary_sha256": binary_sha256, "commands": rows}
        with (root / "role.log").open("w") as log:
            child = subprocess.Popen(base + ["start", "standalone", "--listen", f"127.0.0.1:{free_port()}",
                                             "--management-listen", f"127.0.0.1:{free_port()}"],
                                     env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            start = process_start(child.pid)[19]
            try:
                deadline = time.monotonic() + 60
                while child.poll() is None and time.monotonic() < deadline:
                    ready = subprocess.run(base + ["list", "hosts", "--format", "json"], env=env,
                                           capture_output=True, timeout=5)
                    if ready.returncode == 0:
                        break
                    time.sleep(.2)
                else:
                    raise RuntimeError("local role startup failed: " + clean((root / "role.log").read_text()[-4000:]))
                common = ["engine", "install", "--file", str(description)]
                invoke("strict-no-lock", ["engine", "install", "--file", str(strict), "--format", "json"])
                invoke("no-digest", common + ["--yes", "--format", "json"])
                result, preview = invoke("preview", common + ["--format", "json"])
                if result.returncode or not isinstance(preview, dict) or "digest" not in preview:
                    raise RuntimeError("local host preview failed; see the retained preview output")
                digest, operation = preview["digest"], preview["operation_id"]
                changed_args = ["engine", "install", "--file", str(changed), "--confirm"]
                # Changed bytes can only refuse; never confirm an unchanged plan
                # in this audit, even if a future binary fixes the digest protocol.
                exact, exact_value = invoke("stale-returned-digest", changed_args + [digest, "--yes", "--format", "json"])
                bare, bare_value = invoke("stale-bare-digest", changed_args + [digest.removeprefix("sha256:"), "--yes", "--format", "json"])
                invoke("malformed-digest", common + ["--confirm", "wrong", "--yes", "--format", "json"])
                unindexed, unindexed_value = invoke("unknown-digest", common + ["--confirm", "0" * 64, "--yes", "--format", "json"])
                invoke("cancel-preview", ["engine", "install", "cancel", operation, "--format", "json"])
                invoke("status-cancelled", ["engine", "install", "status", operation, "--format", "json"])
                invoke("cancel-again", ["engine", "install", "cancel", operation, "--format", "json"])
                unknown = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
                for action in ("status", "cancel"):
                    invoke(action + "-unknown", ["engine", "install", action, unknown, "--format", "json"])
                invoke("uninstall-unknown", ["engine", "uninstall", unknown, "--format", "json"])
                invoke("uninstall-no-digest", ["engine", "uninstall", operation, "--yes", "--format", "json"])
                invoke("uninstall-cancelled-preview", ["engine", "uninstall", operation, "--format", "json"])
                invoke("installs", ["engine", "installs", "--format", "json"])
                jobs_ok = True
                if exercise_jobs:
                    for spelling in ("returned", "bare"):
                        _, trial = invoke("job-" + spelling + "-preview", common + ["--format", "json"])
                        if not isinstance(trial, dict) or "digest" not in trial:
                            jobs_ok = False
                            continue
                        consent = trial["digest"] if spelling == "returned" else trial["digest"].removeprefix("sha256:")
                        admission, _ = invoke("job-" + spelling + "-confirm", common + ["--confirm", consent, "--yes", "--format", "json"])
                        if admission.returncode:
                            jobs_ok = False
                            continue
                        operation = trial["operation_id"]
                        active = False
                        deadline = time.monotonic() + 10
                        while time.monotonic() < deadline:
                            _, state = invoke("job-" + spelling + "-status", ["engine", "install", "status", operation, "--format", "json"])
                            if isinstance(state, dict) and state.get("state") in ("downloading", "building"):
                                active = True
                                break
                            if isinstance(state, dict) and state.get("state") in ("failed", "cancelled", "installed"):
                                break
                            time.sleep(.1)
                        if active:
                            refusal, refused = invoke("job-" + spelling + "-uninstall-in-use", ["engine", "uninstall", operation, "--format", "json"])
                            jobs_ok &= refusal.returncode == 20 and isinstance(refused, dict) and refused.get("code") == "installation_in_use"
                        settled = cancel_job(operation, "job-" + spelling)
                        jobs_ok &= active and settled.get("state") == "cancelled" and settled.get("charged") is False
                        removal, removal_plan = invoke("job-" + spelling + "-uninstall-preview", ["engine", "uninstall", operation, "--format", "json"])
                        if removal.returncode == 0 and isinstance(removal_plan, dict):
                            removed, result = invoke("job-" + spelling + "-uninstall-confirm", ["engine", "uninstall", operation, "--confirm", removal_plan["digest"], "--yes", "--format", "json"])
                            jobs_ok &= removed.returncode == 0 and isinstance(result, dict) and result.get("state") == "uninstalled" and not Path(trial["destination"]).exists()
                        else:
                            jobs_ok = False
                # Limits are upper bounds capped by host policy. A separate
                # real role reserving 99% of system memory guarantees shortage.
                stop_role_members(child, start)
                stop_child(child, start)
                capacity_config = root / "capacity-role.yaml"
                capacity_config.write_text("schema_version: 1\nkind: standalone\nname: rental-capacity\nhost:\n  lmcache: auto\n  resource_policy:\n    memory:\n      system:\n        managed_limit: 1%\n        free_reserve: 99%\n")
                base = [str(binary), "--config", str(capacity_config), "--state-dir", str(root / "capacity-state")]
                child = subprocess.Popen(base + ["start", "standalone", "--listen", f"127.0.0.1:{free_port()}",
                                                 "--management-listen", f"127.0.0.1:{free_port()}"],
                                         env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
                start = process_start(child.pid)[19]
                deadline = time.monotonic() + 60
                while child.poll() is None and time.monotonic() < deadline:
                    if subprocess.run(base + ["list", "hosts", "--format", "json"], env=env, capture_output=True, timeout=5).returncode == 0:
                        break
                    time.sleep(.2)
                else:
                    raise RuntimeError("capacity role did not start: " + clean((root / "role.log").read_text()[-4000:]))
                report["capacity_probe_policy"] = "separate role: system.managed_limit=1%, free_reserve=99%"
                capacity_spec = json.loads(description.read_text())
                capacity_path = root / "capacity.json"
                capacity_path.write_text(json.dumps(capacity_spec))
                _, capacity_plan = invoke("capacity-preview", ["engine", "install", "--file", str(capacity_path), "--format", "json"])
                if not isinstance(capacity_plan, dict) or "digest" not in capacity_plan:
                    raise RuntimeError("capacity preview failed")
                capacity_spec["build"]["env"]["OMP_NUM_THREADS"] = "3"
                stale_capacity = root / "stale-capacity.json"
                stale_capacity.write_text(json.dumps(capacity_spec))
                precedence, precedence_value = invoke("stale-before-capacity", ["engine", "install", "--file", str(stale_capacity),
                    "--confirm", capacity_plan["digest"], "--yes", "--format", "json"])
                shortage, shortage_value = invoke("capacity-shortage", ["engine", "install", "--file", str(capacity_path),
                    "--confirm", capacity_plan["digest"], "--yes", "--format", "json"])
                invoke("cancel-capacity-preview", ["engine", "install", "cancel", capacity_plan["operation_id"], "--format", "json"])
                compatible = all(result.returncode == 2 and isinstance(value, dict) and value.get("code") == "confirmation_stale"
                                 for result, value in ((exact, exact_value), (bare, bare_value), (precedence, precedence_value)))
                compatible &= shortage.returncode == 4 and isinstance(shortage_value, dict) and shortage_value.get("code") == "insufficient_memory_headroom"
                # Unknown digest-index entries are stale; a named missing operation
                # is separately operation_not_found, not this lookup failure.
                compatible &= unindexed.returncode == 2 and isinstance(unindexed_value, dict) and unindexed_value.get("code") == "confirmation_stale"
                ready = compatible and jobs_ok
                report.update(ready=ready, reason="preview digest compatibility checks passed" if ready else
                              "installer compatibility or admitted-job cancellation failed; do not rent for this build")
            except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
                report["reason"] = clean(str(error))
            finally:
                # This is also a backstop for exceptions during a cancellation
                # experiment. Scope is the new session of our verified child.
                try:
                    stop_role_members(child, start)
                finally:
                    stop_child(child, start)
    report["role_stopped"] = True
    report["temporary_root_removed"] = True
    return report


def main():
    os.umask(0o022)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--python", default=shutil.which("python3.12") or sys.executable)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--exercise-jobs", action="store_true", help="confirm fresh plans, observe active jobs, cancel and inspect removal")
    parser.add_argument("--audit-memory", help="override memory only for non-executing local protocol checks")
    args = parser.parse_args()
    if args.audit_memory is not None and args.exercise_jobs:
        parser.error("--audit-memory cannot admit installation jobs")
    try:
        report = audit(args.binary, args.python, args.exercise_jobs, args.audit_memory)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        report = {"ready": False, "reason": redact(str(error), [str(Path.home())], [socket.gethostname()]), "commands": []}
    args.out.write_text(json.dumps(report, indent=2) + "\n")
    print(report["reason"])
    return 0 if report["ready"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
