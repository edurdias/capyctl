#!/usr/bin/env python3
"""Exercise installer previews/refusals on a private local role; never build an engine."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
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


def audit(binary, python):
    binary = Path(binary).resolve()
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
               "CAPYCTL_INSTALL_PYTHON_EXECUTABLE": str(Path(python).resolve()),
               "CAPYCTL_INSTALL_PYTHON_VERSION": version}
        (root / "tmp").mkdir()
        for key, leaf in (("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"),
                          ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache"), ("XDG_RUNTIME_DIR", "run")):
            env[key] = str(home / leaf)
            (home / leaf).mkdir(mode=0o700)
        config = root / "role.yaml"
        config.write_text("schema_version: 1\nkind: standalone\nname: rental-check\nhost:\n  lmcache: auto\n")
        base = [str(binary), "--config", str(config), "--state-dir", str(root / "state")]
        spec = json.loads(Path(__file__).with_name("install-description.json").read_text())
        # No interpreter facts are invented: this checks the protocol using the
        # actual local interpreter, not qualification of the rental's Python.
        spec["python"]["version"] = version
        description, strict, changed = (root / name for name in ("description.json", "strict.json", "changed.json"))
        description.write_text(json.dumps(spec))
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

        with (root / "role.log").open("w") as log:
            child = subprocess.Popen(base + ["start", "standalone", "--listen", f"127.0.0.1:{free_port()}",
                                             "--management-listen", f"127.0.0.1:{free_port()}"],
                                     env=env, stdout=log, stderr=subprocess.STDOUT)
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
                    return {"ready": False, "reason": "local host preview failed", "commands": rows}
                digest, operation = preview["digest"], preview["operation_id"]
                changed_args = ["engine", "install", "--file", str(changed), "--confirm"]
                # Changed bytes can only refuse; never confirm an unchanged plan
                # in this audit, even if a future binary fixes the digest protocol.
                exact, exact_value = invoke("stale-returned-digest", changed_args + [digest, "--yes", "--format", "json"])
                invoke("stale-bare-digest", changed_args + [digest.removeprefix("sha256:"), "--yes", "--format", "json"])
                invoke("malformed-digest", common + ["--confirm", "wrong", "--yes", "--format", "json"])
                invoke("unknown-digest", common + ["--confirm", "0" * 64, "--yes", "--format", "json"])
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
                compatible = exact.returncode == 2 and isinstance(exact_value, dict) and exact_value.get("code") == "confirmation_stale"
                report = {"ready": compatible, "reason": "returned preview digest accepted for stale-byte checking" if compatible else
                          "CLI refuses its own preview digest before stale-byte checking; do not rent for this build",
                          "python": version, "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(), "commands": rows}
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
    args = parser.parse_args()
    try:
        report = audit(args.binary, args.python)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        report = {"ready": False, "reason": redact(str(error), [str(Path.home())], [socket.gethostname()]), "commands": []}
    args.out.write_text(json.dumps(report, indent=2) + "\n")
    print(report["reason"])
    return 0 if report["ready"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
