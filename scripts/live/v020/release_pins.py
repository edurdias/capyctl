#!/usr/bin/env python3
"""Checksum-pinned stable vLLM wheels and LMCache installation policy.

Wheel URLs and SHA256s: https://pypi.org/pypi/vllm/0.34.0/json,
read 2026-12-01. These are published digests, not locally qualified bytes.
ADR 0018 A5 audits stable vLLM source at 62d4bc3c.
ADR 0034 and the owner's 2026-12-01 decision permit LMCache 0.5.8
only with vLLM 0.33.0 or SGLang 0.5.23. The November 12
test-only dependency override is superseded, never a resolver option.
"""
import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import signal
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request


VLLM_VERSION = "0.34.0"
VLLM_COMMIT = "62d4bc3c"
VLLM_SHA256 = {
    "x86_64": "79ca4b3cd74aec08c4bf476bdf0cb15735b605ae5368526a2faae1e30f044ca2",
    "aarch64": "7d96231fc141ad4b3a441292b77362b285b335ca7d1b0e2ab441d4ebde82f405",
}
VLLM_WHEEL_ROOTS = {
    "x86_64": "https://files.pythonhosted.org/packages/0b/2c/55f3b76ceadbfc6d515f16b1c17e2e69136c8e54d47be2a94b9f7326f9bb",
    "aarch64": "https://files.pythonhosted.org/packages/04/30/b5c10a1270ef4ed02375c20f0a07dfd4c5e908acde90f63b24e87bb097cd",
}
# PyPI 0.35.0 metadata read 2026-12-08; ADR 0018 A6 audits vLLM 0.35.0 at 4cc0dd4c.
VLLM_035_VERSION = "0.35.0"
VLLM_035_COMMIT = "4cc0dd4c"
VLLM_035_SHA256 = {
    "x86_64": "c1d271311e83a8272ef2b596f28f1145599dde26acdcc38046bb306fc762475b",
    "aarch64": "c83a6cbd23f42e80015d7952c68addc8c4d5605fe13f8374c48d927024ddfe4c",
}
VLLM_035_WHEEL_ROOTS = {
    "x86_64": "https://files.pythonhosted.org/packages/09/35/f754c01813b2828ac02a9d424b1dda5b237ad4eca98081acb331371ead66",
    "aarch64": "https://files.pythonhosted.org/packages/01/b7/898bbb4a9ee1f513c1a7ee65684e60bcdfb901644cd56dbbc0010024f02a",
}
# PyPI 1.0.0 metadata read 2026-12-09; ADR 0018 A7 audits SGLang 1.0.0 at 168f85b3.
SGLANG_100_VERSION = "1.0.0"
SGLANG_100_COMMIT = "168f85b3"
SGLANG_100_SHA256 = {
    "x86_64": "b4a3d63c0ec9ff3fe67bcf3f2cdf981e310ee31204ecf16c356a4b8b8412f47c",
    "aarch64": "c5578649fe2bf628cfc566886a53af5464b964cb42cacfdd4e8fe3580a38b6d2",
}
SGLANG_100_WHEEL_ROOTS = {
    "x86_64": "https://files.pythonhosted.org/packages/d4/6c/ec65f3bb23108dc8a800f0d141be48aec0faf53b6f0ccd4539121428a7a7",
    "aarch64": "https://files.pythonhosted.org/packages/4f/56/c6e3eb240044b006a3e32811ed44fd09ba8c784ebdd6bf4a006d1a5f50ab",
}
LMCACHE_VERSION = "0.5.8"
LMCACHE_COMMIT = "651617efcd556edf27387b646997869a2805fad2"
# ADR 0034 A5 (owner approval 2026-12-08): 0.6.0rc1 lifts opentelemetry-api<=1.40.0.
LMCACHE_060RC1_VERSION = "0.6.0rc1"
LMCACHE_060RC1_COMMIT = "521ac9cd6b92926a92ae84e8b5d4ce5b7a63474e"
LMCACHE_VLLM_034_REFUSAL = (
    "Owner decision 2026-12-01: vLLM 0.34.0 requires opentelemetry-api>=1.45.1; "
    "LMCache 0.5.8 caps it at 1.40.0. The November 12 test-only exception "
    "is superseded; no permitted preserving vLLM/LMCache combination exists."
)
CHUNK_SIZE = 1024 * 1024


def validate_lmcache_packages(packages: dict) -> None:
    """Refuse incompatible supplied environments as well as fresh installations."""
    installed = {name.lower().replace("_", "-"): version
                 for name, version in packages.items()}
    lmcache_ver = installed.get("lmcache")
    if lmcache_ver == LMCACHE_VERSION:
        if "vllm" in installed:
            if installed["vllm"] != "0.33.0":
                raise ValueError(LMCACHE_VLLM_034_REFUSAL)
        elif installed.get("sglang") not in ("0.5.23", "1.0.0"):
            raise ValueError("LMCache 0.5.8 requires vLLM 0.33.0 or SGLang 0.5.23/1.0.0")
    elif lmcache_ver == LMCACHE_060RC1_VERSION:
        if "vllm" in installed:
            if installed["vllm"] not in ("0.34.0", "0.35.0"):
                raise ValueError("LMCache 0.6.0rc1 with vLLM requires vLLM 0.34.0 or 0.35.0")
        elif installed.get("sglang") not in ("0.5.23", "1.0.0"):
            raise ValueError("LMCache 0.6.0rc1 requires vLLM 0.34.0, vLLM 0.35.0 or SGLang 0.5.23/1.0.0")
    else:
        raise ValueError("qualification requires LMCache 0.5.8 or 0.6.0rc1")


def verify_lmcache_startup(environment: Path, evidence: Path, key: str) -> None:
    """Bounded, model-free MP smoke; stdout must pass the setup sanitizer."""
    environment, evidence = Path(environment), Path(evidence)
    result_path = evidence / f"{key}.startup.json"
    metrics_path = evidence / f"{key}.startup.metrics.txt"
    metrics_path.unlink(missing_ok=True)
    result = {"import_lmcache": False, "mp_startup": False, "metrics": False,
              "qualified": False, "startup_timeout_seconds": 90,
              "pool_gib": 0.125, "transfer_mode": "engine_driven",
              "row_metrics_verified": False,
              "required_row_counter_families": [
                  "lookup_hit_tokens", "lookup_requested_tokens", "num_chunks_loaded"],
              "row_metrics_reason": (
                  "LMCache lookup.py records hit/requested only on "
                  "MP_LOOKUP_PREFETCH_END; engine.py records loaded only on "
                  "MP_RETRIEVE_END with retrieved_count>0. Rows must check "
                  "hit/requested after lookup and loaded after positive retrieval.")}
    process = None
    # No inherited collector, coordinator, plugins, or usage reporting in smoke.
    env = {name: value for name, value in os.environ.items()
           if not name.startswith(("LMCACHE_", "OTEL_", "PROMETHEUS_"))}
    env.update(LMCACHE_TRACK_USAGE="false", DO_NOT_TRACK="1")
    started = time.monotonic()
    try:
        probe = subprocess.run(
            [str(environment / "bin/python"), "-c",
             "import lmcache; from importlib.metadata import version; "
             "print(version('lmcache'))"],
            check=True, timeout=30, env=env, capture_output=True, text=True)
        result["import_lmcache"] = True
        # LMCache 0.6.x serves requests over gRPC only (ADR 0034 amendment A6).
        transport = "grpc" if str(probe.stdout).strip().startswith("0.6.") else "zmq"
        result["transport"] = transport
        with socket.socket() as rpc, socket.socket() as http:
            rpc.bind(("127.0.0.1", 0))
            http.bind(("127.0.0.1", 0))
            rpc_port, http_port = rpc.getsockname()[1], http.getsockname()[1]
        command = [
            str(environment / "bin/lmcache"), "server",
            "--host", "127.0.0.1", "--port", str(rpc_port), "--transport", transport,
            "--http-host", "127.0.0.1", "--http-port", str(http_port),
            "--l1-size-gb", "0.125", "--no-l1-use-lazy",
            "--eviction-policy", "LRU", "--eviction-trigger-watermark", "0.8",
            "--eviction-ratio", "0.2", "--supported-transfer-mode", "engine_driven",
        ]
        process = subprocess.Popen(command, env=env, start_new_session=True)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            if process.poll() is not None:
                raise RuntimeError("LMCache MP startup process exited")
            try:
                base = f"http://127.0.0.1:{http_port}"
                with opener.open(base + "/healthcheck", timeout=2) as response:
                    if response.status != 200:
                        raise ValueError("LMCache healthcheck failed")
                with opener.open(base + "/metrics", timeout=2) as response:
                    body = response.read(4 * 1024 * 1024 + 1)
                    if response.status != 200 or len(body) > 4 * 1024 * 1024:
                        raise ValueError("invalid LMCache metrics response")
                text = body.decode()
                names = sorted(set(re.findall(r"^([a-zA-Z_:][a-zA-Z0-9_:]*)"
                                               r"(?:\{[^\n]*\})?\s+[-+0-9.eE]+",
                                               text, re.MULTILINE)))
                # Native observable counter from EventBusSelfMetricsSubscriber:
                # unlike request counters, it reports real bus state before traffic.
                # Source: LMCache subscribers/metrics/event_bus.py (ADR0034).
                native_names = [name for name in names if re.fullmatch(
                    r"lmcache_mp_event_bus_dropped_events(?:_total)?", name)]
                if not native_names:
                    raise ValueError("LMCache native EventBus metrics are absent")
                if process.poll() is not None:
                    raise RuntimeError("LMCache MP process exited during metrics scrape")
                metrics_path.write_text(text)
                result.update(mp_startup=True, metrics=True, metric_names=names,
                              native_metric_names=native_names)
                break
            except (OSError, ValueError, urllib.error.URLError):
                time.sleep(0.25)
        else:
            raise TimeoutError("LMCache MP startup/metrics exceeded 90 seconds")
    finally:
        try:
            if process is not None:
                try:
                    os.killpg(process.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    try:
                        os.killpg(process.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    process.wait(timeout=5)
                result["process_stopped"] = process.returncode is not None
        finally:
            result["elapsed_seconds"] = time.monotonic() - started
            result_path.write_text(json.dumps(result, sort_keys=True, indent=2) + "\n")


@dataclass(frozen=True)
class WheelPin:
    url: str
    sha256: str

    @property
    def filename(self) -> str:
        return self.url.rsplit("/", 1)[-1]


def vllm_wheel(arch: str, version: str = VLLM_VERSION) -> WheelPin:
    """Select the actual release artifact, not an index's mutable candidate."""
    arch = arch.lower()
    arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(arch, arch)
    table = {
        VLLM_VERSION: (VLLM_WHEEL_ROOTS, VLLM_SHA256),
        VLLM_035_VERSION: (VLLM_035_WHEEL_ROOTS, VLLM_035_SHA256),
    }
    if version not in table:
        raise ValueError(f"unsupported vLLM release pin: {version}")
    roots, hashes = table[version]
    if arch not in hashes:
        raise ValueError(f"unsupported architecture: {arch}")
    filename = f"vllm-{version}-cp38-abi3-manylinux_2_28_{arch}.whl"
    return WheelPin(f"{roots[arch]}/{filename}", hashes[arch])


def sglang_wheel(arch: str, version: str = SGLANG_100_VERSION) -> WheelPin:
    """Select the checksum-pinned SGLang cp312 release wheel, not an index candidate."""
    arch = arch.lower()
    arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(arch, arch)
    table = {
        SGLANG_100_VERSION: (SGLANG_100_WHEEL_ROOTS, SGLANG_100_SHA256),
    }
    if version not in table:
        raise ValueError(f"unsupported SGLang release pin: {version}")
    roots, hashes = table[version]
    if arch not in hashes:
        raise ValueError(f"unsupported architecture: {arch}")
    filename = f"sglang-{version}-cp312-cp312-manylinux_2_34_{arch}.whl"
    return WheelPin(f"{roots[arch]}/{filename}", hashes[arch])


def _check_sha256(path: Path, expected: str) -> None:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(CHUNK_SIZE), b""):
            digest.update(chunk)
    actual = digest.hexdigest()
    if actual != expected:
        raise ValueError(f"SHA256 mismatch for {path}: expected {expected}, got {actual}")


def download_wheel(pin: WheelPin, destination: Path) -> Path:
    """Return a verified wheel beneath destination; never publish partial bytes.

    An existing wheel is checked on every invocation. Corrupt cached files fail
    closed, leaving the rejected bytes available for operator investigation.
    """
    destination = Path(destination)
    destination.mkdir(parents=True, exist_ok=True)
    target = destination / pin.filename
    if target.exists():
        _check_sha256(target, pin.sha256)
        return target
    partial = None
    try:
        with tempfile.NamedTemporaryFile(dir=destination, prefix=f".{pin.filename}.",
                                         suffix=".part", delete=False) as output:
            partial = Path(output.name)
            with urllib.request.urlopen(pin.url, timeout=120) as source:
                for chunk in iter(lambda: source.read(CHUNK_SIZE), b""):
                    output.write(chunk)
        _check_sha256(partial, pin.sha256)
        partial.replace(target)
    finally:
        if partial is not None:
            partial.unlink(missing_ok=True)
    return target


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arch", default=platform.machine(),
                        help="x86_64/amd64 or aarch64/arm64 (default: host architecture)")
    parser.add_argument("--destination", required=True, type=Path,
                        help="directory in which to cache the verified wheel")
    args = parser.parse_args()
    try:
        wheel = download_wheel(vllm_wheel(args.arch), args.destination)
    except (OSError, ValueError, urllib.error.URLError) as error:
        parser.exit(1, f"release_pins: {error}\n")
    print(wheel)


if __name__ == "__main__":
    main()
