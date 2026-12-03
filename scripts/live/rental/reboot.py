#!/usr/bin/env python3
"""Reboot telemetry and unmasked accepted-revision checks; standard library only."""
import argparse
from contextlib import closing
import csv
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time

QUERY = "--query-gpu=index,uuid,pci.bus_id,name,memory.total,memory.used,memory.free"
IDENTITY = ("index", "uuid", "pci_bus_id", "name", "total_mib")
MASKING = re.compile(r"memory[-\s]+shape[-\s]+changed|resource\s+policy.*replaced|re[- ]?sized.*(?:deployment|resource\s+policy)", re.I)


def boot_id():
    return Path("/proc/sys/kernel/random/boot_id").read_text().strip()


def save(path, value):
    path = Path(path)
    temporary = path.with_name(path.name + ".partial")
    temporary.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
    temporary.replace(path)


def ssh_ready(evidence):
    """Keep the first resume observation on this kernel boot, including retries."""
    path = Path(evidence) / f"ssh-ready-{boot_id()}.json"
    value = {"boot": boot_id(), "wall_time": time.time(), "monotonic": time.monotonic()}
    try:
        with path.open("x") as stream:
            json.dump(value, stream, sort_keys=True)
            stream.write("\n")
    except FileExistsError:
        value = json.loads(path.read_text())
    return value


def gpu_program():
    candidates = [Path("/usr/bin/nvidia-smi"), Path("/bin/nvidia-smi")]
    candidates.extend(Path(item) / "nvidia-smi" for item in os.get_exec_path() if Path(item).is_absolute())
    for path in candidates:
        if path.is_file() and os.access(path, os.X_OK):
            return str(path)
    raise ValueError("absolute executable nvidia-smi not found")


def parse_gpu(text):
    devices = []
    indices, uuids, buses = set(), set(), set()
    for row in csv.reader(io.StringIO(text), skipinitialspace=True):
        if len(row) != 7:
            raise ValueError("GPU sample must contain all seven requested columns")
        index, uuid, bus, name, total, used, free = (item.strip() for item in row)
        if not all(re.fullmatch(r"[0-9]+", item) for item in (index, total, used, free)):
            raise ValueError("GPU memory metrics and index must be numeric")
        index, total, used, free = map(int, (index, total, used, free))
        if not uuid.startswith("GPU-") or not re.fullmatch(r"[0-9a-fA-F]{4,8}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]", bus) or not name:
            raise ValueError("GPU identity is incomplete")
        # The driver reserves some memory, so used + free is below the total on
        # an idle card (0 + 81079 of 81559 MiB on the rented H100).
        if total <= 0 or used > total or free > total or used + free > total:
            raise ValueError("GPU total/used/free metrics are inconsistent")
        if index in indices or uuid in uuids or bus in buses:
            raise ValueError("duplicate GPU identity")
        indices.add(index)
        uuids.add(uuid)
        buses.add(bus)
        devices.append({"index": index, "uuid": uuid, "pci_bus_id": bus, "name": name,
                        "total_mib": total, "used_mib": used, "free_mib": free})
    if not devices:
        raise ValueError("GPU sample is empty")
    return sorted(devices, key=lambda device: device["index"])


def query_gpu(program, timeout=3, raw_path=None):
    if not Path(program).is_absolute():
        raise ValueError("nvidia-smi must be an absolute executable")
    started = time.monotonic()
    result = subprocess.run([program, QUERY, "--format=csv,noheader,nounits"], env={},
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, timeout=min(timeout, 3), check=True)
    if time.monotonic() - started >= 3:
        raise ValueError("GPU query was too slow for the role's three-second bound")
    if raw_path is not None:
        Path(raw_path).write_text(result.stdout)
    if len(result.stdout) > 65536:
        raise ValueError("GPU sample exceeds the role's output bound")
    return parse_gpu(result.stdout)


def gpu_identity(devices):
    return [tuple(device[key] for key in IDENTITY) for device in devices]


def wait_gpu(program, baseline, ssh_monotonic, bound=180):
    deadline = ssh_monotonic + bound
    attempts = []
    consecutive = 0
    sample = None
    while time.monotonic() < deadline:
        started = time.monotonic()
        attempt = {"seconds_after_ssh": started - ssh_monotonic}
        try:
            sample = query_gpu(program, timeout=min(3, deadline - started))
            if time.monotonic() - started >= 3:
                raise ValueError("GPU query was too slow for role startup")
            if gpu_identity(sample) != gpu_identity(baseline):
                raise ValueError("GPU identity/capacity differs from preboot baseline")
            consecutive += 1
            attempt["sample"] = sample
        except (ValueError, OSError, subprocess.SubprocessError) as error:
            consecutive = 0
            attempt["error"] = str(error)
        attempt["query_seconds"] = time.monotonic() - started
        attempts.append(attempt)
        if consecutive == 3 and time.monotonic() <= deadline:
            return {"ready": True, "seconds_after_ssh": time.monotonic() - ssh_monotonic,
                    "consecutive_successes": consecutive, "attempts": attempts, "sample": sample}
        remaining = deadline - time.monotonic()
        if remaining > 0:
            time.sleep(min(1, remaining))
    return {"ready": False, "seconds_after_ssh": time.monotonic() - ssh_monotonic,
            "consecutive_successes": consecutive, "attempts": attempts}


def stored_configuration(database):
    """SELECT the current frozen document; mode=ro includes committed live WAL."""
    uri = Path(database).resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True, timeout=5)) as connection:
        row = connection.execute(
            "SELECT d.revision,e.effective_json FROM deployments d "
            "JOIN effective_revisions e ON e.deployment_id=d.id AND e.revision=d.revision "
            "WHERE d.name=?", ("rental-a",)).fetchone()
    if row is None:
        raise ValueError("stored accepted rental-a revision not found")
    digest = json.loads(row[1])["host"].get("device_inventory_digest")
    if not isinstance(digest, str) or not digest:
        raise ValueError("stored effective_config.host.device_inventory_digest is missing")
    return {"revision": str(row[0]), "device_inventory_digest": digest}


def stopped_configuration(state):
    """The caller has stopped the role: copy SQLite and any sidecars together."""
    database = Path(state) / "server/srv.sqlite3"
    with tempfile.TemporaryDirectory(prefix="rental-reboot-") as temporary:
        destination = Path(temporary) / database.name
        for suffix in ("", "-wal", "-shm"):
            source = database.with_name(database.name + suffix)
            if source.exists():
                shutil.copyfile(source, destination.with_name(destination.name + suffix))
        return stored_configuration(destination)


def domains(host):
    result = []
    for domain in host["session"]["domains"]:
        capacity = domain["capacity_bytes"]
        if not isinstance(capacity, int) or isinstance(capacity, bool) or capacity <= 0:
            raise ValueError("host memory domain capacity is missing or invalid")
        result.append({key: domain[key] for key in ("domain_id", "kind", "capacity_bytes")})
    if len({domain["domain_id"] for domain in result}) != len(result):
        raise ValueError("host memory domains are duplicated")
    return sorted(result, key=lambda domain: domain["domain_id"])


def snapshot(inspect, hosts, inspected_hosts, stored):
    revision = inspect.get("revision")
    fingerprint = inspect.get("effective_fingerprint")
    if not isinstance(revision, str) or not re.fullmatch(r"[1-9][0-9]*", revision):
        raise ValueError("inspect.revision must be a positive accepted revision string")
    if not isinstance(fingerprint, str) or not fingerprint:
        raise ValueError("inspect.effective_fingerprint is missing")
    if stored["revision"] != revision:
        raise ValueError("stored accepted revision differs from deployment inspect")
    listed = hosts["hosts"]
    if len(listed) != 1 or len(inspected_hosts) != 1:
        raise ValueError("reboot trial requires exactly one listed and inspected host")
    host, inspected = listed[0], inspected_hosts[0]
    if host["host_id"] != inspected["host_id"] or domains(host) != domains(inspected):
        raise ValueError("host inventory list and inspect disagree")
    return {"accepted_revision": revision, "effective_fingerprint": fingerprint,
            "device_inventory_digest": stored["device_inventory_digest"],
            "memory_domains": domains(host),
            "host_id_sha256": hashlib.sha256(host["host_id"].encode()).hexdigest(),
            "desired_state": inspect.get("desired_state"), "observed_state": inspect.get("observed_state")}


def load_snapshot(evidence, label, stored, inspect_suffix="-inspect.json"):
    evidence = Path(evidence)
    read = lambda suffix: json.loads((evidence / (label + suffix)).read_text())
    inspected = [json.loads(path.read_text()) for path in sorted(evidence.glob(label + "-host-*.json"))]
    return snapshot(read(inspect_suffix), read("-hosts.json"), inspected, stored)


def discrete_domains(value):
    return {(domain["domain_id"], domain["kind"]) for domain in value["memory_domains"]} >= {("gpu0", "device"), ("system", "host")}


def compare(before, after, role_log):
    warnings = [line for line in role_log.splitlines() if MASKING.search(line)]
    before_shape = [(domain["domain_id"], domain["kind"]) for domain in before["memory_domains"]]
    after_shape = [(domain["domain_id"], domain["kind"]) for domain in after["memory_domains"]]
    result = {"accepted_revision_same": before["accepted_revision"] == after["accepted_revision"],
              "effective_fingerprint_same": before["effective_fingerprint"] == after["effective_fingerprint"],
              "device_inventory_digest_same": before["device_inventory_digest"] == after["device_inventory_digest"],
              "host_identity_same": before["host_id_sha256"] == after["host_id_sha256"],
              "memorydomains_same": before_shape == after_shape,
              "discrete_domains_present": discrete_domains(before) and discrete_domains(after),
              "masking_warnings": warnings}
    result["valid"] = all(result[key] for key in result if key != "masking_warnings") and not warnings
    return result


def role_logs(evidence):
    return sorted(path.name for path in Path(evidence).glob("role-*.log"))


def current_role_log(evidence, previous):
    logs = set(role_logs(evidence)) - set(previous)
    if len(logs) != 1:
        raise ValueError("exactly one fresh role log required before plain start")
    return (Path(evidence) / logs.pop()).read_text()


def baseline(evidence, state, half, label):
    evidence = Path(evidence)
    stored = stopped_configuration(state)
    save(evidence / f"a-{half}-preboot-stored.json", stored)
    value = load_snapshot(evidence, label, stored)
    if value["desired_state"] != "stopped" or value["observed_state"] != "stopped":
        raise ValueError("preboot accepted revision must be confirmed stopped")
    if not discrete_domains(value):
        raise ValueError("preboot inventory must contain gpu0=device and system=host")
    value["boot"] = boot_id()
    value["wall_time"] = time.time()
    value["gpu_program"] = gpu_program()
    value["gpu"] = query_gpu(value["gpu_program"], raw_path=evidence / f"a-{half}-preboot-gpu.out")
    save(evidence / f"a-{half}-preboot.json", value)


def barrier(evidence, half):
    evidence = Path(evidence)
    before = json.loads((evidence / f"a-{half}-preboot.json").read_text())
    boot = boot_id()
    if before["boot"] == boot:
        raise ValueError("new boot required before GPU barrier")
    ssh = json.loads((evidence / f"ssh-ready-{boot}.json").read_text())
    if ssh["boot"] != boot or not 0 <= ssh["monotonic"] <= time.monotonic():
        raise ValueError("SSH-return monotonic timestamp does not match this boot")
    value = wait_gpu(before["gpu_program"], before["gpu"], ssh["monotonic"])
    value["boot"] = boot
    value["ssh_ready"] = ssh
    value["role_logs_before"] = role_logs(evidence)
    save(evidence / f"a-{half}-gpu-barrier.json", value)
    return value["ready"]


def guard(evidence, state, half):
    evidence = Path(evidence)
    save(evidence / f"a-{half}-guard.json", {"valid": False, "error": "guard did not complete"})
    before = json.loads((evidence / f"a-{half}-preboot.json").read_text())
    telemetry = json.loads((evidence / f"a-{half}-gpu-barrier.json").read_text())
    if not telemetry["ready"] or telemetry["boot"] != boot_id():
        raise ValueError("successful GPU barrier on this boot required before role startup")
    log = current_role_log(evidence, telemetry["role_logs_before"])
    (evidence / f"a-{half}-prestart-role.log").write_text(log)
    stored = stored_configuration(Path(state) / "server/srv.sqlite3")
    save(evidence / f"a-{half}-postrole-stored.json", stored)
    after = load_snapshot(evidence, f"a-{half}-prestart", stored, "-inspect.out")
    save(evidence / f"a-{half}-postrole.json", after)
    result = compare(before, after, log)
    result["retained_deployment_stopped"] = after["desired_state"] == "stopped" and after["observed_state"] == "stopped"
    result["valid"] = result["valid"] and result["retained_deployment_stopped"]
    save(evidence / f"a-{half}-guard.json", result)
    return result["valid"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("ssh-ready", "baseline", "barrier", "guard"))
    parser.add_argument("evidence", type=Path)
    parser.add_argument("args", nargs="*")
    args = parser.parse_args()
    try:
        if args.action == "ssh-ready":
            ssh_ready(args.evidence)
        elif args.action == "baseline":
            state, half, label = args.args
            baseline(args.evidence, state, half, label)
        elif args.action == "barrier":
            return 0 if barrier(args.evidence, *args.args) else 1
        elif args.action == "guard":
            return 0 if guard(args.evidence, *args.args) else 1
    except (ValueError, KeyError, TypeError, OSError, sqlite3.Error, subprocess.SubprocessError) as error:
        print(f"MASKED/invalid reboot trial: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
