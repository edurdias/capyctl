#!/usr/bin/env python3
"""Reference custom video engine adapter for Keystone (`api: videos`).

Stdlib-only loopback HTTP server implementing Keystone's custom video contract:
  GET    /health
  GET    /idle
  POST   /v1/videos                 (application/json or multipart/form-data)
  GET    /v1/videos/{id}
  GET    /v1/videos/{id}/content
  DELETE /v1/videos/{id}

Plug in any real local video generator by setting `VIDEO_RENDER_CMD` (via
`--approve-env VIDEO_RENDER_CMD` on `keystone engine add` and `--engine-env` on
`deploy model`, or inside a wrapper script). The command runs with:
  VIDEO_MODEL_DIR   - deployment model directory
  VIDEO_PROMPT_FILE - UTF-8 text file containing the prompt
  VIDEO_DURATION    - requested duration in seconds
  VIDEO_IMAGE_FILE  - uploaded image file path (when provided)
  VIDEO_AUDIO_FILE  - uploaded audio file path (when provided)
  VIDEO_OUTPUT_FILE - target MP4 path the command must write

Without `VIDEO_RENDER_CMD`, the server renders a short test clip with `ffmpeg`
(when installed) or writes a minimal valid MP4 header so you can exercise the
Keystone submit/poll/stage/download/delete flow before wiring up a GPU runtime.
"""

import argparse
import base64
import email.parser
import email.policy
import hmac
import json
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

# Minimal ftyp+moov MP4 bytes used only when neither VIDEO_RENDER_CMD nor ffmpeg is present.
MINIMAL_MP4 = (
    b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom"
    b"\x00\x00\x00\x08free"
    b"\x00\x00\x00\x08mdat"
)


def _descendant_pids(root_pid: int) -> List[int]:
    children: Dict[int, List[int]] = {}
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        try:
            stat_txt = (proc_root / entry / "stat").read_text(encoding="utf-8")
            rparen = stat_txt.rfind(")")
            ppid = int(stat_txt[rparen + 2 :].split()[1])
            children.setdefault(ppid, []).append(pid)
        except OSError:
            continue
    out: List[int] = []
    stack = list(children.get(root_pid, []))
    while stack:
        p = stack.pop()
        if p > 1:
            out.append(p)
            stack.extend(children.get(p, []))
    return out


def _terminate_tree(proc: subprocess.Popen, timeout: float = 3.0) -> None:
    if proc.poll() is not None:
        return
    pids = _descendant_pids(proc.pid) + ([proc.pid] if proc.pid > 1 else [])
    for p in pids:
        try:
            os.kill(p, signal.SIGTERM)
        except OSError:
            pass
    try:
        proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        pids2 = _descendant_pids(proc.pid) + ([proc.pid] if proc.pid > 1 else [])
        for p in pids2:
            try:
                os.kill(p, signal.SIGKILL)
            except OSError:
                pass
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            pass


class Job:
    def __init__(self, job_id: str, workdir: Path) -> None:
        self.id = job_id
        self.workdir = workdir
        self.status = "queued"
        self.progress = 0
        self.error: Optional[Dict[str, str]] = None
        self.output_path = workdir / "output.mp4"
        self.proc: Optional[subprocess.Popen] = None
        self.cancelled = False


class EngineState:
    def __init__(self, model_dir: Path, served_name: str, api_key: Optional[str]) -> None:
        self.model_dir = model_dir
        self.served_name = served_name
        self.api_key = api_key
        self.lock = threading.Lock()
        self.jobs: Dict[str, Job] = {}

    def active_count(self) -> int:
        with self.lock:
            return sum(1 for j in self.jobs.values() if j.status in ("queued", "in_progress"))

    def authorize(self, header_value: Optional[str]) -> bool:
        if not self.api_key:
            return True
        if not header_value or not header_value.lower().startswith("bearer "):
            return False
        token = header_value[7:].strip()
        return hmac.compare_digest(token.encode("utf-8"), self.api_key.encode("utf-8"))

    def shutdown_all(self) -> None:
        with self.lock:
            procs = [j.proc for j in self.jobs.values() if j.proc is not None and j.proc.poll() is None]
        for proc in procs:
            _terminate_tree(proc, timeout=3.0)


def decode_data_or_b64(val: str) -> bytes:
    if val.startswith("data:") and "," in val:
        val = val.split(",", 1)[1]
    return base64.b64decode(val)


def parse_request_body(
    content_type: str, body: bytes
) -> Tuple[Dict[str, Any], Optional[bytes], Optional[bytes]]:
    lower = content_type.lower()
    if lower.startswith("application/json"):
        data = json.loads(body.decode("utf-8"))
        img_raw = data.get("image") or data.get("input_reference") or data.get("first_frame")
        aud_raw = data.get("audio") or data.get("input_audio")
        img = decode_data_or_b64(img_raw) if isinstance(img_raw, str) else None
        aud = decode_data_or_b64(aud_raw) if isinstance(aud_raw, str) else None
        return data, img, aud
    if lower.startswith("multipart/form-data"):
        raw = f"Content-Type: {content_type}\r\nMIME-Version: 1.0\r\n\r\n".encode("utf-8") + body
        msg = email.parser.BytesParser(policy=email.policy.default).parsebytes(raw)
        fields: Dict[str, Any] = {}
        img: Optional[bytes] = None
        aud: Optional[bytes] = None
        for part in msg.iter_parts():
            name = part.get_param("name", header="content-disposition")
            payload = part.get_payload(decode=True) or b""
            if name in ("image", "input_reference", "first_frame"):
                img = payload
            elif name in ("audio", "input_audio"):
                aud = payload
            elif name:
                fields[name] = payload.decode("utf-8", errors="replace").strip()
        return fields, img, aud
    raise ValueError(f"unsupported Content-Type: {content_type}")


def run_job(
    state: EngineState,
    job: Job,
    prompt: str,
    duration: float,
    img_path: Optional[Path],
    aud_path: Optional[Path],
) -> None:
    prompt_path = job.workdir / "prompt.txt"
    prompt_path.write_text(prompt, encoding="utf-8")

    with state.lock:
        if job.cancelled:
            job.status = "cancelled"
            return
        job.status = "in_progress"
        job.progress = 10

    render_cmd = os.environ.get("VIDEO_RENDER_CMD", "").strip()
    ffmpeg = shutil.which("ffmpeg")
    cmd: Optional[List[str]] = None
    env = dict(os.environ)

    if render_cmd:
        cmd = shlex.split(render_cmd)
        env["VIDEO_MODEL_DIR"] = str(state.model_dir)
        env["VIDEO_PROMPT_FILE"] = str(prompt_path)
        env["VIDEO_DURATION"] = str(duration)
        env["VIDEO_OUTPUT_FILE"] = str(job.output_path)
        if img_path is not None:
            env["VIDEO_IMAGE_FILE"] = str(img_path)
        if aud_path is not None:
            env["VIDEO_AUDIO_FILE"] = str(aud_path)
    elif ffmpeg:
        cmd = [ffmpeg, "-y", "-hide_banner", "-loglevel", "error"]
        if img_path is not None:
            cmd += ["-loop", "1", "-i", str(img_path)]
        else:
            cmd += ["-f", "lavfi", "-i", f"color=c=0x1e293b:s=320x240:r=24:d={duration}"]
        if aud_path is not None:
            cmd += ["-i", str(aud_path)]
        else:
            cmd += ["-f", "lavfi", "-i", f"anullsrc=r=44100:cl=mono:d={duration}"]
        cmd += [
            "-t",
            str(duration),
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
            str(job.output_path),
        ]

    log_path = job.workdir / "render.log"
    try:
        if cmd is None:
            job.output_path.write_bytes(MINIMAL_MP4)
            rc = 0
        else:
            with open(log_path, "wb") as log_f:
                # Keep child inside Keystone's process group (do not start_new_session).
                proc = subprocess.Popen(
                    cmd,
                    env=env,
                    stdout=log_f,
                    stderr=subprocess.STDOUT,
                )
                with state.lock:
                    job.proc = proc
                    if job.cancelled:
                        _terminate_tree(proc, timeout=3.0)
                start = time.time()
                while proc.poll() is None:
                    elapsed = time.time() - start
                    est = min(95, 10 + int((elapsed / max(2.0, duration * 2.0)) * 85))
                    with state.lock:
                        if not job.cancelled and job.status == "in_progress":
                            job.progress = max(job.progress, est)
                    time.sleep(0.25)
                rc = proc.wait()

        with state.lock:
            job.proc = None
            if job.cancelled:
                job.status = "cancelled"
            elif rc == 0 and job.output_path.is_file() and job.output_path.stat().st_size > 0:
                job.status = "completed"
                job.progress = 100
            else:
                tail = ""
                try:
                    tail = log_path.read_text(encoding="utf-8", errors="replace")[-400:]
                except OSError:
                    pass
                job.status = "failed"
                job.error = {"message": f"render exited with rc={rc}: {tail.strip()}"}
    except Exception as exc:
        with state.lock:
            job.proc = None
            if job.cancelled:
                job.status = "cancelled"
            else:
                job.status = "failed"
                job.error = {"message": str(exc)}


def make_handler(state: EngineState):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt: str, *args: Any) -> None:
            sys.stderr.write(f"[custom-video] {self.address_string()} - {fmt % args}\n")
            sys.stderr.flush()

        def send_json(self, code: int, payload: Any) -> None:
            raw = json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            if path == "/health":
                self.send_json(200, {"status": "ok", "model": state.served_name})
                return
            if path == "/idle":
                active = state.active_count()
                self.send_json(200, {"busy": active > 0, "active_jobs": active})
                return
            if not state.authorize(self.headers.get("Authorization")):
                self.send_json(401, {"error": {"message": "unauthorized"}})
                return
            if path.startswith("/v1/videos/") and path.endswith("/content"):
                job_id = path[len("/v1/videos/") : -len("/content")]
                with state.lock:
                    job = state.jobs.get(job_id)
                    status = job.status if job else None
                    out_path = job.output_path if job else None
                if not job:
                    self.send_json(404, {"error": {"message": "video job not found"}})
                    return
                if status != "completed" or not out_path or not out_path.is_file():
                    self.send_json(409, {"error": {"message": f"video not ready ({status})"}})
                    return
                size = out_path.stat().st_size
                self.send_response(200)
                self.send_header("Content-Type", "video/mp4")
                self.send_header("Content-Length", str(size))
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                with open(out_path, "rb") as f:
                    while True:
                        chunk = f.read(65536)
                        if not chunk:
                            break
                        self.wfile.write(chunk)
                return
            if path.startswith("/v1/videos/"):
                job_id = path[len("/v1/videos/") :]
                with state.lock:
                    job = state.jobs.get(job_id)
                    if not job:
                        self.send_json(404, {"error": {"message": "video job not found"}})
                        return
                    payload = {
                        "id": job.id,
                        "status": job.status,
                        "progress": job.progress,
                        "error": job.error,
                    }
                self.send_json(200, payload)
                return
            self.send_json(404, {"error": {"message": "not found"}})

        def do_POST(self) -> None:
            path = self.path.split("?", 1)[0]
            if path != "/v1/videos":
                self.send_json(404, {"error": {"message": "not found"}})
                return
            if not state.authorize(self.headers.get("Authorization")):
                self.send_json(401, {"error": {"message": "unauthorized"}})
                return
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length) if length > 0 else b""
            ct = self.headers.get("Content-Type", "")
            try:
                fields, img, aud = parse_request_body(ct, body)
            except Exception as exc:
                self.send_json(400, {"error": {"message": f"invalid request: {exc}"}})
                return

            if fields.get("model") != state.served_name:
                self.send_json(
                    400, {"error": {"message": f"unknown model {fields.get('model')}"}}
                )
                return

            prompt = str(fields.get("prompt") or "")
            try:
                duration = float(fields.get("duration", 2.0))
            except (TypeError, ValueError):
                duration = 2.0
            duration = max(1.0, min(30.0, duration))

            job_id = f"eng_{uuid.uuid4().hex[:20]}"
            workdir = Path(tempfile.mkdtemp(prefix=f"capy-video-{job_id}-"))
            os.chmod(workdir, 0o700)
            img_path: Optional[Path] = None
            aud_path: Optional[Path] = None
            if img:
                img_path = workdir / "input.img"
                img_path.write_bytes(img)
            if aud:
                aud_path = workdir / "input.aud"
                aud_path.write_bytes(aud)

            job = Job(job_id, workdir)
            with state.lock:
                state.jobs[job_id] = job
            t = threading.Thread(
                target=run_job,
                args=(state, job, prompt, duration, img_path, aud_path),
                daemon=True,
            )
            t.start()
            self.send_json(202, {"id": job_id, "status": "queued"})

        def do_DELETE(self) -> None:
            path = self.path.split("?", 1)[0]
            if not state.authorize(self.headers.get("Authorization")):
                self.send_json(401, {"error": {"message": "unauthorized"}})
                return
            if not path.startswith("/v1/videos/"):
                self.send_json(404, {"error": {"message": "not found"}})
                return
            job_id = path[len("/v1/videos/") :]
            proc = None
            workdir = None
            with state.lock:
                job = state.jobs.pop(job_id, None)
                if job:
                    job.cancelled = True
                    job.status = "cancelled"
                    proc = job.proc
                    workdir = job.workdir
            if not job:
                self.send_json(404, {"error": {"message": "video job not found"}})
                return
            if proc is not None:
                _terminate_tree(proc, timeout=3.0)
            if workdir is not None:
                shutil.rmtree(workdir, ignore_errors=True)
            self.send_response(204)
            self.send_header("Content-Length", "0")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()

    return Handler


def main() -> int:
    parser = argparse.ArgumentParser(description="Keystone custom video engine reference adapter")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--model-dir", required=True)
    parser.add_argument("--model", required=True)
    args = parser.parse_args()

    api_key = os.environ.get("VIDEO_API_KEY")
    state = EngineState(Path(args.model_dir), args.model, api_key)
    server = ThreadingHTTPServer((args.host, args.port), make_handler(state))

    def handle_sig(_signum: int, _frame: Any) -> None:
        state.shutdown_all()
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, handle_sig)
    signal.signal(signal.SIGINT, handle_sig)
    try:
        server.serve_forever()
    finally:
        state.shutdown_all()
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
