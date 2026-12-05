#!/usr/bin/env python3
"""Durable rental stage cursor and redacted exports; standard library only."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import signal
import socket
import subprocess
import sys
import stat
import time
import uuid

ORDER = ("setup", "a-old-before", "a-old-after", "a-upgrade", "a-new-after", "b", "c")
REBOOTS = {"a-old-before", "a-upgrade", "a-adopt-before"}


def atomic_json(path, value):
    path = Path(path)
    tmp = path.with_name(path.name + ".partial")
    with tmp.open("w") as stream:
        json.dump(value, stream, indent=2, sort_keys=True)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())
    tmp.replace(path)
    fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def digest(value):
    return hashlib.sha256(value.encode()).hexdigest()


def identity(root):
    root = Path(root)
    disk = subprocess.check_output(["findmnt", "-n", "-o", "UUID", "-T", str(root)], text=True).strip()
    if not disk:
        raise ValueError("disk UUID unavailable: select a persistent filesystem image")
    return {"disk": digest(disk), "host": digest(socket.gethostname()),
            "machine": digest(Path("/etc/machine-id").read_text().strip()),
            "boot": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
            "root_inode": root.stat().st_ino, "state_inode": (root / "state").stat().st_ino,
            "token": (root / "session-token").read_text().strip()}


def stages(optional, adopt=False, mode="full"):
    if mode in ("continuation-e", "continuation-de"):
        if adopt or optional != (mode == "continuation-de"):
            raise ValueError("E-only excludes the installer; E/D requires it; neither includes reboot adoption")
        return ["setup", "e"] + (["d"] if optional else [])
    if mode == "continuation-d":
        if adopt or not optional:
            raise ValueError("D-only continuation requires the installer and cannot include reboot adoption")
        return ["setup", "d"]
    if mode == "continuation-cd":
        if adopt:
            raise ValueError("C/D continuation cannot include reboot adoption")
        return ["setup", "c"] + (["d"] if optional else [])
    if mode != "full":
        raise ValueError("unknown session mode")
    order = list(ORDER)
    if adopt:
        order[5:5] = ["a-adopt-before", "a-adopt-after"]
    return order + (["d"] if optional else [])


def new_state(found, release, optional, seconds, adopt=False, mode="full"):
    stages(optional, adopt, mode)
    return {"schema": 1, "identity": found, "release": release, "optional": optional, "adopt": adopt,
            "mode": mode, "session_scope": (
                "Separate session and machine; earlier A/B/C evidence is not included"
                if mode != "full" else "Full session on one machine"),
            "completed": [], "pending_reboot": None, "reboot_verified": [],
            "created": time.time(), "deadline": time.time() + seconds}


def verify_identity(state, found):
    for key in ("disk", "host", "machine", "root_inode", "state_inode", "token"):
        if not found.get(key) or found[key] != state["identity"].get(key):
            raise ValueError(f"{key} changed or missing: disk/state/host must survive the reboot; stop the rental")


def next_action(state):
    last = state["completed"][-1] if state["completed"] else None
    if last in REBOOTS and last not in state["reboot_verified"]:
        return "reboot"
    order = stages(state["optional"], state.get("adopt", False), state.get("mode", "full"))
    return order[len(state["completed"])] if len(state["completed"]) < len(order) else "done"


def complete_stage(state, stage):
    if next_action(state) != stage:
        raise ValueError("stage order violation")
    state["completed"].append(stage)


def arm_reboot(state, found):
    verify_identity(state, found)
    if next_action(state) != "reboot":
        raise ValueError("reboot preconditions not recorded")
    if state["pending_reboot"]:
        return False
    state["pending_reboot"] = {"stage": state["completed"][-1], "boot": found["boot"],
                                "recorded": time.time()}
    return True


def resume_reboot(state, found):
    verify_identity(state, found)
    pending = state["pending_reboot"]
    if not pending or pending["boot"] == found["boot"]:
        raise ValueError("new kernel boot id not observed")
    state["reboot_verified"].append(pending["stage"])
    state["pending_reboot"] = None
    state["identity"]["boot"] = found["boot"]


def validate_manifest(root, entries):
    root = Path(root).resolve()
    for entry in entries:
        if entry["kind"] == "path":
            path = Path(entry["path"]).resolve()
            if path != root and root not in path.parents:
                raise ValueError("cleanup manifest names a path outside the private root")
        elif entry["kind"] != "namespace":
            raise ValueError("unknown external mutation: automatic cleanup refused")


def capture_status(root, label):
    root = Path(root)
    done = root / (label + ".exit")
    if done.exists():
        return int(done.read_text().strip())
    if (root / (label + ".pending")).exists():
        raise ValueError("ambiguous command interrupted before exit was recorded; inspect before continuing")
    return None


def snapshot(root):
    result = {}
    root = Path(root)
    for path in [root] + sorted(root.rglob("*")):
        st = path.lstat()
        item = {"mode": st.st_mode, "uid": st.st_uid, "gid": st.st_gid,
                "size": st.st_size, "mtime_ns": st.st_mtime_ns, "ctime_ns": st.st_ctime_ns,
                "inode": st.st_ino}
        if path.is_symlink():
            item["link"] = os.readlink(path)
        elif path.is_file():
            h = hashlib.sha256()
            with path.open("rb") as stream:
                for block in iter(lambda: stream.read(1024 * 1024), b""):
                    h.update(block)
            item["sha256"] = h.hexdigest()
        result[str(path.relative_to(root))] = item
    return result


def state_matches(value, expected):
    deployment = value.get("deployment", value)
    if deployment.get("observed_state") != expected:
        return False
    if expected == "ready":
        return deployment.get("ready_instances", 0) > 0
    return True


def idle_seconds(root):
    """Keep progress from readable files even while installer caches disappear."""
    newest = None
    root = Path(root)
    for directory, dirs, names in os.walk(root):
        if Path(directory) == root:
            dirs[:] = [name for name in dirs if name != "export"]
        for name in names:
            if name.startswith("export-cache.json"):
                continue
            try:
                st = (Path(directory) / name).stat(follow_symlinks=False)
            except FileNotFoundError:
                # uv atomically renames/removes cache entries during installs.
                continue
            if not stat.S_ISREG(st.st_mode):
                continue
            newest = st.st_mtime if newest is None else max(newest, st.st_mtime)
    return 0 if newest is None else max(0, int(time.time() - newest))


def redact(text, homes=(), hosts=()):
    for home in sorted(set(homes), key=len, reverse=True):
        if home:
            text = text.replace(home, "/home/me")
    for host in sorted(set(hosts), key=len, reverse=True):
        if host and host not in ("localhost", "127.0.0.1"):
            text = text.replace(host, "rented-machine")
    text = re.sub(r"(?i)(bearer\s+)[^\s\"']+", r"\1[redacted]", text)
    text = re.sub(r"(?i)((?:api[_-]?key|inference[_-]?key|admin[_-]?token|engine[_-]?key|access[_-]?token|secret|password|authorization)[\"']?\s*[:=]\s*)(\[[^\]]*\]|\"[^\"]*\"|'[^']*'|[^,\s}\]]+)", r'\1"[redacted]"', text)
    text = re.sub(r"\b(?:capy_[A-Za-z0-9_-]+|hf_[A-Za-z0-9]+)\b", "[redacted]", text)
    return text

def install_evidence(root, operation):
    """Retain only this session's installer diagnostics, before removal or exit."""
    root = Path(root)
    if not re.fullmatch(r"[0-9A-HJKMNP-TV-Z]{26}", operation):
        raise ValueError("invalid installation operation")
    job = root / "d/home/data/capyctl/engine-installs" / operation
    if job.is_symlink() or not job.resolve().is_relative_to(root.resolve()):
        raise ValueError("installation journal is a symlink or outside the session")
    saved = root / "results/install-jobs" / operation
    saved.mkdir(mode=0o700, parents=True, exist_ok=True)
    previous = saved / "diagnostics.json"
    signatures = json.loads(previous.read_text()).get("source_signatures", {}) if previous.is_file() else {}
    for name in ("build.log", "job.json", "plan.json", "receipt.incomplete.json", "receipt.complete.json"):
        source, target = job / name, saved / name
        if not source.is_file() or source.is_symlink():
            continue
        st = source.stat()
        signature = [st.st_dev, st.st_ino, st.st_mtime_ns, st.st_size]
        if target.is_file() and signatures.get(name) == signature:
            continue
        text = redact(source.read_text(errors="replace"),
                      [str(root), os.environ.get("ORIGINAL_HOME", "")], [socket.gethostname()])
        partial = target.with_name(name + ".partial")
        partial.write_text(text)
        partial.replace(target)
        signatures[name] = signature
    def document(name):
        path = saved / name
        return json.loads(path.read_text()) if path.is_file() else {}
    journal = document("job.json")
    error = journal.get("error")
    command, basis, candidates = None, "not recorded by the feature build", []
    log = (saved / "build.log").read_text() if (saved / "build.log").is_file() else ""
    if error:
        plan = document("plan.json")
        candidates = [invocation["argv"] for invocation in plan.get("invocations", [])]
        receipt = document("receipt.incomplete.json")
        python = plan.get("host", {}).get("python") or {}
        if error.startswith("command_failed") and receipt and plan.get("spec", {}).get("python") and not receipt.get("toolchain", {}).get("python") and python.get("executable"):
            command = [python["executable"], "-I", "-S", "-B", "-c",
                       "import sys; print('.'.join(map(str,sys.version_info[:3])))"]
            basis = "inferred from failed measurement before Python was recorded"
        elif "ensurepip" in log:
            matches = [argv for argv in candidates if "venv" in argv and "-m" in argv]
            if len(matches) == 1:
                command, basis = matches[0], "inferred from ensurepip failure output"
        elif re.search(r"(?m)^ERROR: (?:Could not find a version|No matching distribution)", log):
            matches = [argv for argv in candidates if argv[1:3] == ["-m", "pip"] and "install" in argv]
            if len(matches) == 1:
                command, basis = matches[0], "inferred from pip resolution output"
    status = re.search(r"exit status: (\d+)", error or "")
    command = shlex.join(command) if command else None
    result = {"operation_id": operation, "state": journal.get("state"), "error": error,
              "source_present": job.is_dir(), "exit_status": int(status[1]) if status else None,
              "failing_command": command, "command_basis": basis, "command_candidates": candidates,
              "source_signatures": signatures,
              "log_excerpt": log[-2000:]}
    result["summary"] = (f"state={result['state']}; error={error}; exit_status={result['exit_status']}; "
                         f"failing command={command or 'not recorded'} ({basis}); "
                         f"see install-jobs/{operation}/build.log and job.json; "
                         f"log tail: {result['log_excerpt']}").replace("\n", " ")
    atomic_json(saved / "diagnostics.json", result)
    return result



def export(root):
    root = Path(root)
    dest = root / "export"
    operations = root / "d/operations"
    if operations.is_file():
        for operation in dict.fromkeys(operations.read_text().splitlines()):
            install_evidence(root, operation)
    dest.mkdir(mode=0o700, exist_ok=True)
    hosts = [socket.gethostname()]
    homes = [os.environ.get("ORIGINAL_HOME", ""), str(root)]
    allowed = (".json", ".jsonl", ".tsv", ".txt", ".log", ".out", ".exit", ".sha256", ".stdout", ".stderr")
    sources = {}
    # Only deliberately generated text evidence. Never raw state, credentials, databases or argv.
    for path in (root / "results").rglob("*"):
        if path.is_file() and not path.is_symlink() and (path.suffix in allowed or "-connect." in path.name or path.name == "cd-commands.sh"):
            sources[str(path.relative_to(root / "results"))] = path
    for name in ("session.json", "created.json", "settings.env"):
        if (root / name).is_file():
            sources[name] = root / name
    # Only known namespace evidence and terminal markers, never engine environments.
    for name in ("namespace.json", "cleanup.json", "mutations.txt", "arm.exit"):
        for pattern in (f"c/*/{name}", f"d/{name}"):
            for path in root.glob(pattern):
                sources[str(Path("cleanup-manifests") / path.relative_to(root))] = path
    cache_path = root / "export-cache.json"
    cache = json.loads(cache_path.read_text()) if cache_path.exists() else {}
    for name, path in sources.items():
        st = path.stat()
        signature = [st.st_ino, st.st_mtime_ns, st.st_size]
        target = dest / name
        prior = cache.get(name, {})
        if prior.get("source") == signature and target.is_file():
            continue
        data = redact(path.read_text(errors="replace"), homes, hosts).encode()
        target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        partial = target.with_name(target.name + ".partial")
        partial.write_bytes(data)
        partial.replace(target)
        cache[name] = {"source": signature, "sha256": hashlib.sha256(data).hexdigest()}
    atomic_json(cache_path, cache)
    sums = "".join(f"{cache[name]['sha256']}  {name}\n" for name in sorted(sources))
    target = dest / "SHA256SUMS"
    if not target.exists() or target.read_text() != sums:
        target.write_text(sums)


def record(root, row, part, verdict, reason):
    if verdict not in ("pass", "fail", "skip", "blocked", "observed", "invalid"):
        raise ValueError("unknown verdict")
    results = Path(root) / "results"
    with (results / "results.tsv").open("a") as stream:
        stream.write("\t".join((row, part, verdict, reason.replace("\n", " ").replace("\t", " "))) + "\n")
    # Same core row fields as the certification campaigns, with session provenance.
    state = json.loads((Path(root) / "session.json").read_text())
    doc = {"id": row, "part": part, "verdict": verdict, "reason": reason,
           "started": time.time(), "finished": time.time(), "evidence": sorted(p.name for p in results.iterdir() if p.is_file()),
           "release": state["release"], "session_mode": state.get("mode", "full"),
           "session_scope": state.get("session_scope", "Full session on one machine"),
           "identity": state["identity"], "qualification": False}
    with (results / "ledger.jsonl").open("a") as stream:
        stream.write(json.dumps(doc, sort_keys=True) + "\n")


def pid_alive(path):
    path = Path(path)
    if not path.exists():
        return False
    doc = json.loads(path.read_text())
    try:
        fields = Path(f"/proc/{doc['pid']}/stat").read_text().rsplit(")", 1)[1].split()
        return (Path("/proc/sys/kernel/random/boot_id").read_text().strip() == doc["boot"]
                and fields[0] != "Z" and fields[19] == doc["ticks"])
    except FileNotFoundError:
        return False


def pid_record(pid, path):
    atomic_json(path, {"pid": pid, "ticks": Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19],
                       "boot": Path("/proc/sys/kernel/random/boot_id").read_text().strip()})


def verify_assets(directory, version):
    if not re.fullmatch(r"0\.\d+\.\d+", version):
        raise ValueError("invalid release version")
    directory = Path(directory)
    names = ("install.sh", f"capyctl-{version}-linux-x86_64.tar.gz")
    manifest = directory / "SHA256SUMS"
    if not manifest.is_file() or any(not (directory / name).is_file() for name in names):
        raise ValueError("release assets missing: install.sh, SHA256SUMS and the x86_64 archive are required")
    expected = {}
    for line in manifest.read_text().splitlines():
        parts = line.split(maxsplit=1)
        if len(parts) == 2:
            expected[parts[1].removeprefix("*").removeprefix("./")] = parts[0]
    for name in names:
        hashed = hashlib.sha256()
        with (directory / name).open("rb") as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                hashed.update(block)
        if hashed.hexdigest() != expected.get(name):
            raise ValueError(f"release asset checksum mismatch: {name}")
    return hashlib.sha256(manifest.read_bytes()).hexdigest()


def owned_group(pid):
    """A process-group id that is safe to signal: a group led by one of our own processes.

    killpg(1, sig) is kill(-1, sig), which signals every process the user owns.
    The recorded id must be an integer above 1, not our own group, a group
    whose leader is that process, and owned by this user.
    """
    if isinstance(pid, bool) or not isinstance(pid, int) or pid <= 1 or pid == os.getpgrp() or pid == os.getpid():
        raise ValueError(f"recorded worker pid {pid!r} is not a signalable process group; cleanup refused")
    try:
        if os.getpgid(pid) != pid or os.stat(f"/proc/{pid}").st_uid != os.geteuid():
            raise ValueError("owned worker is not its detached process-group leader; cleanup refused")
    except (ProcessLookupError, FileNotFoundError):
        return None
    return pid


def terminate_worker(path, seconds=15):
    if not pid_alive(path):
        return
    worker = json.loads(Path(path).read_text())
    pid = owned_group(worker["pid"])
    if pid is None:
        return
    try:
        os.killpg(pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    deadline = time.monotonic() + seconds
    while pid_alive(path) and time.monotonic() < deadline:
        time.sleep(0.1)
    if pid_alive(path):
        # Still the recorded process (same boot and start time): not a reused id.
        try:
            os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        deadline = time.monotonic() + 2
        while pid_alive(path) and time.monotonic() < deadline:
            time.sleep(0.1)
    if pid_alive(path):
        raise ValueError("owned worker did not exit; cleanup refused")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=("init", "next", "complete", "arm", "resume", "verify", "snapshot", "export", "install-evidence", "record", "capture-status", "pid-record", "pid-alive", "stop-worker", "assets-check", "manifest-check", "manifest-namespace", "redact", "state-check", "idle"))
    parser.add_argument("root")
    parser.add_argument("args", nargs="*")
    a = parser.parse_args()
    if a.command == "redact":
        for line in sys.stdin:
            print(redact(line.rstrip("\n"), [os.environ.get("RENTAL_REDACT_HOME", "")],
                         [os.environ.get("RENTAL_REDACT_TARGET", ""), os.environ.get("RENTAL_REDACT_TARGET", "").split("@")[-1]]), flush=True)
        return
    root = Path(a.root)
    if a.command == "install-evidence":
        print(json.dumps(install_evidence(root, a.args[0]), sort_keys=True))
        return
    if a.command == "idle":
        print(idle_seconds(root))
        return
    if a.command == "state-check":
        try:
            value = json.loads(root.read_text())
            if not isinstance(value, dict):
                raise ValueError("deployment status is not an object")
            matches = state_matches(value, a.args[0])
        except (ValueError, OSError, TypeError, AttributeError) as error:
            print(f"Invalid deployment status: {error}", file=sys.stderr)
            sys.exit(2)
        sys.exit(0 if matches else 1)
    file = root / "session.json"
    if a.command == "assets-check":
        print(verify_assets(root, a.args[0]))
        return
    if a.command == "stop-worker":
        terminate_worker(root)
        return
    if a.command == "init":
        mode = a.args[4] if len(a.args) > 4 else "full"
        if file.exists():
            if json.loads(file.read_text()).get("mode", "full") != mode:
                raise ValueError("session mode changed: use a fresh output directory and private root")
            verify_identity(json.loads(file.read_text()), identity(root))
            return
        (root / "state").mkdir(mode=0o700, exist_ok=True)
        (root / "results").mkdir(mode=0o700, exist_ok=True)
        (root / "session-token").write_text(str(uuid.uuid4()))
        atomic_json(file, new_state(identity(root), a.args[0], a.args[1] == "1", int(a.args[2]), len(a.args) > 3 and a.args[3] == "1", mode))
        atomic_json(root / "created.json", [{"kind": "path", "path": str(root)}])
        return
    if a.command == "snapshot":
        print(json.dumps(snapshot(root), sort_keys=True))
        return
    if a.command == "capture-status":
        value = capture_status(root, a.args[0])
        print("new" if value is None else value)
        return
    if a.command == "pid-record":
        pid_record(int(a.args[0]), root)
        return
    if a.command == "pid-alive":
        sys.exit(0 if pid_alive(root) else 1)
    if a.command == "manifest-namespace":
        path = root / "created.json"
        entries = json.loads(path.read_text())
        entry = {"kind": "namespace", "name": a.args[0], "scope": "anonymous", "undo": "verified-process-exit"}
        if entry not in entries:
            entries.append(entry)
            atomic_json(path, entries)
        return
    if a.command == "manifest-check":
        validate_manifest(root, json.loads((root / "created.json").read_text()))
        return
    if a.command == "export":
        export(root)
        return
    if a.command == "record":
        record(root, *a.args)
        return
    state = json.loads(file.read_text())
    found = identity(root)
    verify_identity(state, found)
    if a.command == "next":
        if time.time() > state["deadline"]:
            raise ValueError("session deadline reached: collect and clean up; do not continue billing")
        print(next_action(state))
    elif a.command == "complete":
        complete_stage(state, a.args[0])
        atomic_json(file, state)
    elif a.command == "arm":
        armed = arm_reboot(state, found)
        atomic_json(file, state)
        print("new" if armed else "pending")
    elif a.command == "resume":
        resume_reboot(state, found)
        atomic_json(file, state)
    elif a.command == "verify":
        print("IDENTITY_OK")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        print(redact(str(error), [os.environ.get("HOME", "")], [socket.gethostname()]), file=sys.stderr)
        sys.exit(1)
