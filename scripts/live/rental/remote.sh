#!/usr/bin/env bash
# Internal remote entry point. run.sh owns SSH, deadlines, collection and reboots.
set -euo pipefail
umask 077
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# Namespace runners source the original definitions without reinitializing
# their already verified environment. Never serialize shell functions: older
# Bash versions relocate conditional heredocs when printing `declare -f`.
if [[ ${1:-} != library ]]; then
ROOT=$(cd "$HERE/.." && pwd)
SESSION_ROOT=$ROOT
ORIGINAL_HOME=${ORIGINAL_HOME:-$HOME}
export ORIGINAL_HOME SESSION_ROOT ROOT
# Never inherit a role, a model store or authentication from the image.
while IFS='=' read -r key _; do
  case $key in CAPYCTL_*|HF_TOKEN|HUGGING_FACE_HUB_TOKEN|HF_HUB_OFFLINE|TRANSFORMERS_OFFLINE) unset "$key" ;; esac
done < <(env)
# shellcheck source=/dev/null
. "$ROOT/settings.env"
export HOME=$ROOT/home XDG_CONFIG_HOME=$ROOT/home/.config XDG_CACHE_HOME=$ROOT/cache
export XDG_DATA_HOME=$ROOT/home/.local/share XDG_STATE_HOME=$ROOT/home/.local/state
export XDG_RUNTIME_DIR=$ROOT/home/run
export TMPDIR=$ROOT/tmp UV_CACHE_DIR=$ROOT/cache/uv UV_PYTHON_INSTALL_DIR=$ROOT/python
export HF_HOME=$ROOT/cache/huggingface TORCH_HOME=$ROOT/cache/torch
export TRITON_CACHE_DIR=$ROOT/cache/triton CUDA_CACHE_PATH=$ROOT/cache/cuda
export CAPYCTL_MODELS_ROOT=$ROOT/models CAPYCTL_MODEL_SOURCES_ROOT=$ROOT/models/sources
export EVIDENCE=$ROOT/results OLD_BIN=$ROOT/installs/0.1.12/bin/capyctl NEW_BIN=$ROOT/installs/$UPGRADE_VERSION/bin/capyctl
export RELEASE_BIN=$ROOT/installs/$RELEASE_VERSION/bin/capyctl INSTALL_BIN=$ROOT/bin/install-feature/capyctl
export SG_ENV=$ROOT/envs/sglang VLLM_ENV=$ROOT/envs/vllm SG_ADOPT_ENV=$ROOT/envs/sglang-adopt
export D_ENV=$ROOT/envs/installer-tools
export MODEL_REPO=Qwen/Qwen3-0.6B MODEL_REV=c1899de289a04d12100db370d81485cdf75e47ca
export MODEL_PATH=$ROOT/models/qwen
BIN=$OLD_BIN
# Stable session-wide compiler environment, also inherited by scoped roles.
export CUDA_HOME=$SESSION_ROOT/cuda
export PATH=$SESSION_ROOT/cuda/bin:$SESSION_ROOT/cuda-env/bin:$PATH
export LD_LIBRARY_PATH=$SESSION_ROOT/cuda/lib64${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
export SESSION_PYTHON=$SESSION_ROOT/cuda-env/bin/python3
mkdir -p "$ROOT/home" "$ROOT/home/run" "$ROOT/tmp" "$ROOT/cache" "$ROOT/results" "$ROOT/config"
fi
session() {
  # Collection and the worker both retain installer evidence. Serialize their
  # atomic replacements, including the shared export cache, without a PID lock.
  if [[ $1 == export || $1 == install-evidence ]]; then
    /usr/bin/flock --timeout 30 "$SESSION_ROOT/.evidence.lock" \
      python3 "$SESSION_ROOT/live/session.py" "$1" "$SESSION_ROOT" "${@:2}"
  else
    python3 "$SESSION_ROOT/live/session.py" "$1" "$SESSION_ROOT" "${@:2}"
  fi
}
cli() { "$BIN" --config "$ROOT/config/standalone.yaml" --state-dir "$ROOT/state" "$@"; }
record() {
  session record "$@" || return
  if [ "${REQUIRE_ROW_EXPORT_ACK:-0}" = 1 ]; then
    local rows acknowledged=0 n
    rows=$(wc -l <"$EVIDENCE/ledger.jsonl")
    for n in {1..180}; do
      if read -r acknowledged 2>/dev/null <"$SESSION_ROOT/exported-rows" &&
          [[ $acknowledged =~ ^[0-9]+$ ]] && [ "$acknowledged" -ge "$rows" ]; then return 0; fi
      sleep 1
    done
    echo 'Workstation did not acknowledge copying this result within three minutes' >&2
    return 1
  fi
}
manifest_namespace() { session manifest-namespace "$1"; }
capture() {
  local label=$1 prior rc
  shift
  prior=$(python3 "$SESSION_ROOT/live/session.py" capture-status "$EVIDENCE" "$label") || return
  if [ "$prior" != new ]; then return "$prior"; fi
  printf 'started\n' >"$EVIDENCE/$label.pending"
  if "$@" >"$EVIDENCE/$label.out" 2>&1; then rc=0; else rc=$?; fi
  printf '%s\n' "$rc" >"$EVIDENCE/$label.exit.partial"
  mv "$EVIDENCE/$label.exit.partial" "$EVIDENCE/$label.exit"
  return "$rc"
}
role_up() {
  local pid log n
  if python3 "$SESSION_ROOT/live/session.py" pid-alive "$ROOT/role.json"; then return; fi
  mkdir -p "$ROOT/config" "$ROOT/state"
  if [ ! -f "$ROOT/config/standalone.yaml" ]; then
    printf 'schema_version: 1\nkind: standalone\nname: rental\nhost:\n  lmcache: auto\n' >"$ROOT/config/standalone.yaml"
  fi
  log=$EVIDENCE/role-$(date -u +%Y%m%dT%H%M%S%N).log
  "$BIN" --state-dir "$ROOT/state" --config "$ROOT/config/standalone.yaml" start standalone \
    --listen 127.0.0.1:18643 --management-listen 127.0.0.1:18644 >"$log" 2>&1 &
  pid=$!
  python3 "$SESSION_ROOT/live/session.py" pid-record "$ROOT/role.json" "$pid"
  for n in {1..60}; do
    if cli list hosts --format json >"$EVIDENCE/hosts-current.json" 2>/dev/null; then return; fi
    kill -0 "$pid" 2>/dev/null || { tail -30 "$log"; return 1; }
    sleep 1
  done
  echo 'standalone did not become reachable in 60 seconds' >&2
  return 1
}
role_down() {
  local pid n
  if ! python3 "$SESSION_ROOT/live/session.py" pid-alive "$ROOT/role.json"; then return; fi
  pid=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["pid"])' "$ROOT/role.json")
  # kill -TERM with an empty, 0 or 1 value would signal far more than the role.
  if [[ ! $pid =~ ^[0-9]+$ ]] || ((pid <= 1)); then echo "recorded role pid '$pid' is not signalable; refusal to reboot or delete state" >&2; return 1; fi
  kill -TERM "$pid"
  for n in {1..90}; do
    if ! python3 "$SESSION_ROOT/live/session.py" pid-alive "$ROOT/role.json"; then rm -f "$ROOT/role.json"; return; fi
    sleep 1
  done
  echo 'role did not stop cleanly; refusal to reboot or delete state' >&2
  return 1
}
ready() {
  local name=$1 label=$2 expected=${3:-ready} attempts=${4:-120} n rc
  for ((n=0; n<attempts; n++)); do
    if cli status deployment "$name" --format json >"$EVIDENCE/$label-status.json" 2>"$EVIDENCE/$label-status-error.txt"; then
      rc=0
      python3 "$SESSION_ROOT/live/session.py" state-check "$EVIDENCE/$label-status.json" "$expected" || rc=$?
      case $rc in
        0) cli status deployment "$name" >"$EVIDENCE/$label-status.txt"; return ;;
        1) ;; # Valid state, not the requested state yet.
        *) echo "Status checker failed (exit $rc), not an engine-state observation" >&2; return "$rc" ;;
      esac
    fi
    if ((n + 1 < attempts)); then sleep 5; fi
  done
  return 1
}
evidence() {
  local label=$1 name=$2 path host index=0
  cli status deployment "$name" --format json >"$EVIDENCE/$label-status.json" 2>&1 || true
  cli status deployment "$name" >"$EVIDENCE/$label-status.txt" 2>&1 || true
  cli inspect deployment "$name" --format json >"$EVIDENCE/$label-inspect.json" 2>&1 || true
  cli inspect config --format json >"$EVIDENCE/$label-config.json" 2>&1 || true
  cli list hosts --format json >"$EVIDENCE/$label-hosts.json" 2>&1 || true
  while IFS= read -r host; do
    [ -n "$host" ] || continue
    index=$((index + 1))
    cli inspect host "$host" --format json >"$EVIDENCE/$label-host-$index.json" 2>&1 || true
  done < <(python3 - "$EVIDENCE/$label-hosts.json" <<'PY'
import json, sys
def hosts(value):
    if isinstance(value, dict):
        name = value.get('id') or value.get('host_id')
        if name and ('name' in value or 'capabilities' in value):
            yield name
        for child in value.values():
            yield from hosts(child)
    elif isinstance(value, list):
        for child in value:
            yield from hosts(child)
try:
    print('\n'.join(dict.fromkeys(hosts(json.load(open(sys.argv[1]))))))
except (ValueError, OSError):
    pass
PY
  )
  grep -hiE 'inventory|placement|publication' "$EVIDENCE"/role-*.log >"$EVIDENCE/$label-placement.txt" || true
  while IFS= read -r -d '' path; do
    index=$((index + 1))
    tail -150 "$path" >"$EVIDENCE/$label-engine-$index.log"
  done < <(find "$ROOT/state" -type f -name '*.log' -print0)
}
chat() {
  local name=$1 label=$2
  python3 "$SESSION_ROOT/live/probe.py" chat "$ROOT/state" "$name" "$EVIDENCE/$label-chat.json"
}
state_snapshot() { python3 "$SESSION_ROOT/live/session.py" snapshot "$ROOT/state" >"$1"; }
write_deployment() {
  local file=$1 name=$2 engine=$3 model=$4 context=${5:-4096}
  python3 - "$file" "$name" "$engine" "$model" "$context" <<'PY'
import json, sys
json.dump(dict(name=sys.argv[2], engine=sys.argv[3], model=sys.argv[4],
               residency='restart_only', lifecycle=dict(activation='explicit'),
               timeouts=dict(initialize='600s', wake='600s'),
               engine_config=dict(context_length=int(sys.argv[5]), max_concurrent_requests=1)), open(sys.argv[1], 'w'), indent=2)
PY
}
fingerprint() {
  local env=$1 label=$2
  "$ROOT/tools/uv" pip freeze --python "$env/bin/python3" >"$EVIDENCE/$label-freeze.txt"
  "$env/bin/python3" -I "$SESSION_ROOT/live/probe.py" fingerprint >"$EVIDENCE/$label-fingerprint.json"
}
setup_toolkit() {
  local system_home
  system_home=$(python3 - "$SESSION_ROOT" <<'PY'
import sys
sys.path.insert(0, sys.argv[1] + '/live')
from probe import toolkit_plan
plan = toolkit_plan(sys.argv[1])
print(plan['cuda_home'] if plan['source'] == 'system' else '')
PY
)
  if [ ! -x "$SESSION_PYTHON" ]; then
    "$SESSION_ROOT/tools/uv" venv --python 3.12.12 --managed-python "$SESSION_ROOT/cuda-env"
  fi
  if [ -n "$system_home" ] && [ "$system_home" != "$CUDA_HOME" ]; then
    if [ ! -e "$CUDA_HOME" ]; then ln -s "$system_home" "$CUDA_HOME"; fi
  elif [ ! -x "$CUDA_HOME/bin/nvcc" ]; then
    "$SESSION_ROOT/tools/uv" pip install --python "$SESSION_PYTHON" \
      'nvidia-cuda-nvcc==13.0.88' 'nvidia-cuda-crt==13.0.88' \
      'nvidia-nvvm==13.0.88' 'nvidia-cuda-cccl==13.0.85' \
      'nvidia-cuda-runtime==13.0.96' 'nvidia-cublas==13.1.0.3' 'nvidia-curand==10.4.0.35'
    "$SESSION_PYTHON" "$SESSION_ROOT/live/probe.py" assemble-toolkit "$CUDA_HOME"
  fi
  fingerprint "$SESSION_ROOT/cuda-env" toolkit
  "$SESSION_PYTHON" "$SESSION_ROOT/live/probe.py" toolkit-fingerprint "$CUDA_HOME" >"$EVIDENCE/toolkit-files.json"
  "$CUDA_HOME/bin/nvcc" --version >"$EVIDENCE/nvcc-version.txt"
  gcc --version >"$EVIDENCE/gcc-version.txt"
  g++ --version >"$EVIDENCE/gxx-version.txt"
}
ensure_adopt_environment() {
  # Called only by the optional stage, never a prerequisite of core A/B.
  if [ -f "$EVIDENCE/adopt-environment-complete.txt" ]; then return; fi
  "$ROOT/tools/uv" venv --python 3.12.12 --managed-python --seed "$SG_ADOPT_ENV"
  "$ROOT/tools/uv" pip install --python "$SG_ADOPT_ENV/bin/python3" --prerelease=allow 'sglang==0.5.22'
  # Preserve torch/kernel pins: any resolver conflict stops, never use --no-deps.
  "$ROOT/tools/uv" pip freeze --python "$SG_ADOPT_ENV/bin/python3" >"$ROOT/adopt-constraints.txt"
  "$ROOT/tools/uv" pip install --python "$SG_ADOPT_ENV/bin/python3" --no-build-isolation \
    --constraint "$ROOT/adopt-constraints.txt" 'lmcache==0.5.6'
  fingerprint "$SG_ADOPT_ENV" adopt
  printf 'complete\n' >"$EVIDENCE/adopt-environment-complete.txt"
}
ensure_vllm_environment() {
  if [ -f "$EVIDENCE/vllm-environment-complete.txt" ]; then return; fi
  "$SESSION_ROOT/tools/uv" venv --python 3.12.12 --managed-python --seed "$VLLM_ENV"
  "$SESSION_ROOT/tools/uv" pip install --python "$VLLM_ENV/bin/python3" 'vllm==0.32.0' --torch-backend=cu130
  fingerprint "$VLLM_ENV" vllm
  printf 'complete\n' >"$EVIDENCE/vllm-environment-complete.txt"
}
setup_versions() {
  # D uses the supplied feature binary, not any published runtime release.
  case ${SESSION_MODE:-full} in
    continuation-d) ;;
    continuation-cd|continuation-e|continuation-de) printf '%s\n' "$RELEASE_VERSION" ;;
    *) printf '%s\n' 0.1.12 0.2.0 "$RELEASE_VERSION" ;;
  esac
}
stage_setup() {
  local version archive model_python
  local -a versions
  mapfile -t versions < <(setup_versions)
  [ "$(uname -m)" = x86_64 ] || { echo 'x86_64 required'; return 1; }
  python3 "$SESSION_ROOT/live/probe.py" preflight "$SESSION_ROOT" >"$EVIDENCE/image-preflight.json"
  for version in "${versions[@]}"; do
    [ -x "$ROOT/installs/$version/bin/capyctl" ] && continue
    archive=$ROOT/assets/$version
    python3 "$HERE/session.py" assets-check "$archive" "$version" >"$EVIDENCE/capyctl-$version-assets.sha256"
    PREFIX="$ROOT/installs/$version" CAPYCTL_INSTALL_BASE_URL="file://$archive" \
      sh "$archive/install.sh" --version "$version"
    cp "$ROOT/installs/$version/share/capyctl/BUILDINFO" "$EVIDENCE/capyctl-$version-BUILDINFO.txt"
    "$ROOT/installs/$version/bin/capyctl" version >"$EVIDENCE/capyctl-$version-version.txt"
    sha256sum "$ROOT/installs/$version/bin/capyctl" >"$EVIDENCE/capyctl-$version.sha256"
  done
  if [ "${SESSION_MODE:-full}" = continuation-e ]; then
    nvidia-smi --query-gpu=name,uuid,pci.bus_id,driver_version,memory.total,compute_cap --format=csv >"$EVIDENCE/gpu.txt"
    record SETUP complete pass 'Published-style installer with local checksum-verified E release; no toolkit, model or engine environment'
    return
  fi
  mkdir -p "$ROOT/tools"
  (cd "$ROOT/assets"; sha256sum -c uv-x86_64-unknown-linux-gnu.tar.gz.sha256)
  tar -xzf "$ROOT/assets/uv-x86_64-unknown-linux-gnu.tar.gz" -C "$ROOT/tools" --strip-components=1 uv-x86_64-unknown-linux-gnu/uv
  "$ROOT/tools/uv" --version >"$EVIDENCE/uv-version.txt"
  sha256sum "$ROOT/tools/uv" >"$EVIDENCE/uv.sha256"
  setup_toolkit
  if [[ ${SESSION_MODE:-full} = continuation-d || ${SESSION_MODE:-full} = continuation-de ]]; then
    "$ROOT/tools/uv" venv --python 3.12.12 --managed-python --seed "$D_ENV"
    "$ROOT/tools/uv" pip install --python "$D_ENV/bin/python3" 'huggingface-hub==1.33.0'
    fingerprint "$D_ENV" installer-tools
    model_python=$D_ENV/bin/python3
  else
    if [ ! -f "$EVIDENCE/sglang-environment-complete.txt" ]; then
      "$ROOT/tools/uv" venv --python 3.12.12 --managed-python --seed "$SG_ENV"
      "$ROOT/tools/uv" pip install --python "$SG_ENV/bin/python3" --prerelease=allow 'sglang==0.5.21'
      fingerprint "$SG_ENV" sglang
      printf 'complete\n' >"$EVIDENCE/sglang-environment-complete.txt"
    fi
    model_python=$SG_ENV/bin/python3
  fi
  "$model_python" - "$MODEL_REPO" "$MODEL_REV" "$MODEL_PATH" <<'PY'
from huggingface_hub import snapshot_download
import sys
snapshot_download(sys.argv[1], revision=sys.argv[2], local_dir=sys.argv[3], token=False)
PY
  python3 "$SESSION_ROOT/live/session.py" snapshot "$MODEL_PATH" >"$EVIDENCE/model-files.json"
  nvidia-smi --query-gpu=name,uuid,pci.bus_id,driver_version,memory.total,compute_cap --format=csv >"$EVIDENCE/gpu.txt"
  if [[ ${SESSION_MODE:-full} = continuation-d || ${SESSION_MODE:-full} = continuation-de ]]; then
    record SETUP complete pass 'Installer interpreter/tools, private toolkit and pinned model prepared; no C engine environments'
  else
    record SETUP complete pass 'Published checksum-verified binaries, pinned model and fresh SGLang environment'
  fi
}
# BEGIN worker supervision
# The detached worker must always leave a durable, atomic stage exit. A trapped
# signal records the real status; SIGKILL or host loss cannot be trapped, so
# `status` publishes 125 (outcome unknown, never an observed engine result).
WORKER_TIMEOUT=${WORKER_TIMEOUT:-2700}
WORKER_KILL_AFTER=${WORKER_KILL_AFTER:-30}
WORKER_LOST_STATUS=125
export WORKER_TIMEOUT
worker_py() {
  HERE=$HERE /usr/bin/python3 - "$@" <<'PY'
import fcntl, json, os, signal, sys, time
from pathlib import Path


def sync_replace(path, text):
    path = Path(path)
    partial = path.with_name(path.name + '.partial')
    with partial.open('w') as stream:
        stream.write(text)
        stream.flush()
        os.fsync(stream.fileno())
    partial.replace(path)
    fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def stat_row(pid):
    try:
        raw = Path('/proc/%d/stat' % pid).read_text()
        tail = raw.rsplit(')', 1)[1].split()
        return dict(pid=pid, comm=raw[raw.index('(') + 1:raw.rindex(')')], state=tail[0], ppid=int(tail[1]),
                    pgid=int(tail[2]), sid=int(tail[3]), start=tail[19])
    except (OSError, IndexError, ValueError):
        return None


def table():
    rows = {}
    for name in os.listdir('/proc'):
        row = stat_row(int(name)) if name.isdigit() else None
        if row:
            rows[row['pid']] = row
    return rows


def session_of(root):
    if root <= 0:
        return -root
    try:
        return os.getsid(root)
    except OSError:
        return root


def descendants(rows, root):
    children = {}
    for row in rows.values():
        children.setdefault(row['ppid'], []).append(row['pid'])
    found, stack = set(), [root] if root > 0 else []
    while stack:
        for child in children.get(stack.pop(), ()):
            if child not in found:
                found.add(child)
                stack.append(child)
    return found


def detail(row):
    pid = row['pid']
    out = dict(row)
    try:
        out['uid'] = os.stat('/proc/%d' % pid).st_uid
        out['cmdline'] = Path('/proc/%d/cmdline' % pid).read_bytes().replace(b'\0', b' ').decode(errors='replace')[:300]
        out['wchan'] = Path('/proc/%d/wchan' % pid).read_text()
        out['fds'] = ['%s=%s' % (name, os.readlink('/proc/%d/fd/%s' % (pid, name)))
                      for name in sorted(os.listdir('/proc/%d/fd' % pid), key=int)[:24]]
    except OSError:
        pass
    return out


def snapshot(target, root, label):
    # A negative root names a dead worker: its session id only, no descendants.
    root = int(root)
    rows = table()
    sid = session_of(root)
    # sid 0 is every kernel thread, not a session of ours.
    scope = descendants(rows, root) | {pid for pid, row in rows.items() if sid > 0 and row['sid'] == sid}
    if root > 0:
        scope.add(root)
    scope = (scope & set(rows)) - {os.getpid()}
    doc = dict(label=label, recorded_at=time.time(), root=root, sid=sid, root_alive=root in rows,
               processes=[detail(rows[pid]) for pid in sorted(scope)])
    sync_replace(target, json.dumps(doc, indent=2, sort_keys=True) + '\n')


def victims(root):
    # Never a signal target unless an integer above 1: kill(1, ...) and, worse,
    # kill(-1, ...) must be unreachable from any recorded or computed id.
    if root <= 1:
        raise SystemExit('refusing to supervise root %d' % root)
    rows = table()
    sid = session_of(root)
    # Only our own descendants in the worker's session; deliberately detached
    # (setsid) anchors such as the namespace guardian belong to cleanup_c.
    found = {}
    for pid in sorted(descendants(rows, root) - {os.getpid(), root}):
        try:
            mine = os.stat('/proc/%d' % pid).st_uid == os.geteuid()
        except OSError:
            continue
        if pid > 1 and mine and rows[pid]['sid'] == sid and rows[pid]['state'] != 'Z':
            found[pid] = rows[pid]['start']
    return found


def terminate(root, grace):
    root = int(root)
    report = dict(terminated=[], killed=[])
    for sig, key, seconds in ((signal.SIGTERM, 'terminated', float(grace)), (signal.SIGKILL, 'killed', 2.0)):
        deadline = time.monotonic() + seconds
        sent = set()
        while True:
            alive = victims(root)
            if not alive:
                break
            for pid, start in alive.items():
                if pid not in sent:
                    sent.add(pid)
                    report[key].append(pid)
                    # Same process still (an id reused since the scan is not ours).
                    row = stat_row(pid)
                    if row is None or row['start'] != start:
                        continue
                    try:
                        os.kill(pid, sig)
                    except ProcessLookupError:
                        pass
            if time.monotonic() >= deadline:
                break
            time.sleep(.1)
        if not victims(root):
            break
    report['survivors'] = sorted(victims(root))
    print(json.dumps(report, sort_keys=True))


def child_start(pid, parent):
    pid, parent = int(pid), int(parent)
    row = stat_row(pid) if pid > 1 and parent > 1 else None
    if row and row['ppid'] == parent and os.stat('/proc/%d' % pid).st_uid == os.geteuid():
        print(row['start'])


def stop_child(pid, parent, start):
    pid, parent = int(pid), int(parent)
    if pid <= 1 or parent <= 1 or parent != os.getppid() or not start:
        return
    try:
        descriptor = os.pidfd_open(pid)
    except ProcessLookupError:
        return
    try:
        row = stat_row(pid)
        if (row and row['ppid'] == parent and row['start'] == start
                and os.stat('/proc/%d' % pid).st_uid == os.geteuid()):
            signal.pidfd_send_signal(descriptor, signal.SIGTERM)
    except ProcessLookupError:
        pass
    finally:
        os.close(descriptor)


def publish(stage, rc, reason, signame, note):
    root, evidence = Path(os.environ['ROOT']), Path(os.environ['EVIDENCE'])
    limit = int(os.environ['WORKER_TIMEOUT'])
    rc = int(rc)
    try:
        started = int((root / ('stage-%s.pending' % stage)).read_text().strip())
    except (FileNotFoundError, ValueError):
        started = None
    elapsed = None if started is None else max(0, int(time.time() - started))
    if signame == 'TERM' and elapsed is not None and elapsed >= limit - 5:
        reason, note = 'deadline', 'worker deadline of %ds reached' % limit
    text = {
        'completed': 'Stage exited %d' % rc,
        'worker_lost': 'Worker disappeared without recording an exit (outer timeout, SIGKILL or host loss); outcome unknown, not an observed engine failure',
        'deadline': 'Worker deadline of %ds reached after %ss; interrupted, outcome unknown' % (limit, elapsed),
        'interrupted': 'Worker interrupted by SIG%s after %ss; outcome unknown' % (signame, elapsed),
        'stage_signal': 'Stage process killed by SIG%s after %ss; outcome unknown' % (signame, elapsed),
        'worker_exited': 'Worker shell exited %d before the stage completed; outcome unknown' % rc,
    }[reason]
    with (root / ('stage-%s.exit.lock' % stage)).open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        final = root / ('stage-%s.exit' % stage)
        if final.exists():
            return
        doc = dict(schema=1, stage=stage, exit=rc, reason=reason, observed=reason == 'completed', signal=signame or None,
                   detail=note or None, elapsed_seconds=elapsed, deadline_seconds=limit, recorded_at=time.time())
        sync_replace(evidence / ('stage-%s-exit.json' % stage), json.dumps(doc, indent=2, sort_keys=True) + '\n')
        if reason != 'completed':
            sys.path.insert(0, os.environ['HERE'])
            import session
            session.record(root, 'WORKER', stage, 'invalid', text + (': ' + note if note else ''))
        sync_replace(final, '%d\n' % rc)


command, args = sys.argv[1], sys.argv[2:]
{'snapshot': snapshot, 'terminate': terminate, 'publish': publish, 'child-start': child_start, 'stop-child': stop_child}[command](*args)
PY
}
worker_publish() { worker_py publish "$@"; }
worker_watch() {
  # One late snapshot, taken before the outer deadline destroys the evidence of a hang.
  # Short sleeps only: a long-lived orphaned sleeper would hold the worker's log open.
  local stage=$1 end=$((SECONDS + (WORKER_TIMEOUT > 240 ? WORKER_TIMEOUT - 120 : WORKER_TIMEOUT / 2)))
  while ((SECONDS < end)); do
    sleep 1
    kill -0 "$WORKER_PID" 2>/dev/null || return 0
  done
  worker_py snapshot "$EVIDENCE/stage-$stage-tree-late.json" "$WORKER_PID" late
}
worker_on_signal() {
  local code=$((128 + $(kill -l "$1")))
  [ "$WORKER_DONE" = 0 ] || exit "$code"
  WORKER_DONE=1
  trap '' HUP INT TERM
  worker_py snapshot "$EVIDENCE/stage-$WORKER_STAGE-tree-signal.json" "$WORKER_PID" "$1"
  worker_py terminate "$WORKER_PID" 12 >"$EVIDENCE/stage-$WORKER_STAGE-teardown.json"
  worker_publish "$WORKER_STAGE" "$code" interrupted "$1" ''
  exit "$code"
}
worker_on_exit() {
  local rc=$1
  [ "$WORKER_DONE" = 0 ] || return 0
  WORKER_DONE=1
  worker_py terminate "$WORKER_PID" 12 >"$EVIDENCE/stage-$WORKER_STAGE-teardown.json"
  [ "$rc" != 0 ] || rc=$WORKER_LOST_STATUS
  worker_publish "$WORKER_STAGE" "$rc" worker_exited '' ''
}
worker_execute() {
  local rc=0 stage_pid watcher watcher_start
  WORKER_STAGE=$1 WORKER_DONE=0 WORKER_PID=$$
  trap 'worker_on_signal HUP' HUP
  trap 'worker_on_signal INT' INT
  trap 'worker_on_signal TERM' TERM
  trap 'worker_on_exit $?' EXIT
  set +e
  ( set -e; "stage_${WORKER_STAGE//-/_}" ) & stage_pid=$!
  worker_watch "$WORKER_STAGE" & watcher=$!
  watcher_start=$(worker_py child-start "$watcher" "$WORKER_PID")
  wait "$stage_pid"; rc=$?
  worker_py stop-child "$watcher" "$WORKER_PID" "$watcher_start"; wait "$watcher" 2>/dev/null
  WORKER_DONE=1
  if (( rc > 128 && rc < 193 )); then
    worker_publish "$WORKER_STAGE" "$rc" stage_signal "$(kill -l $((rc - 128)))" '' || exit "$WORKER_LOST_STATUS"
  else
    worker_publish "$WORKER_STAGE" "$rc" completed '' '' || exit "$WORKER_LOST_STATUS"
  fi
  exit "$rc"
}
worker_limit() {
  # Outer last-resort caps. C is four arms of at most ARM_SECONDS plus the
  # vLLM environment; D polls an installation for up to 3750 seconds. Progress
  # is judged by the driver (`idle`), long before any of these.
  case $1 in
    c) printf '%s\n' "${WORKER_TIMEOUT_C:-4800}" ;;
    d) printf '%s\n' "${WORKER_TIMEOUT_D:-4500}" ;;
    e) printf '%s\n' "${WORKER_TIMEOUT_E:-900}" ;;
    *) printf '%s\n' "$WORKER_TIMEOUT" ;;
  esac
}
worker_spawn() {
  local limit
  limit=$(worker_limit "$1")
  date +%s >"$ROOT/stage-$1.pending"
  WORKER_TIMEOUT=$limit nohup setsid timeout --kill-after="$WORKER_KILL_AFTER" "$limit" bash "$HERE/remote.sh" execute "$1" >"$EVIDENCE/stage-$1.log" 2>&1 </dev/null &
  python3 "$HERE/session.py" pid-record "$ROOT/worker.json" "$!"
}
worker_status() {
  local stage=$1 pid=0
  [ ! -f "$ROOT/stage-$stage.exit" ] || { cat "$ROOT/stage-$stage.exit"; return; }
  if python3 "$HERE/session.py" pid-alive "$ROOT/worker.json"; then echo running; return; fi
  # The worker may have published between the two checks above.
  [ ! -f "$ROOT/stage-$stage.exit" ] || { cat "$ROOT/stage-$stage.exit"; return; }
  [ -f "$ROOT/stage-$stage.pending" ] || { echo "stage $stage was not launched" >&2; return 1; }
  [ ! -f "$ROOT/worker.json" ] || pid=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["pid"])' "$ROOT/worker.json")
  worker_py snapshot "$EVIDENCE/stage-$stage-tree-lost.json" "-$pid" worker_lost
  worker_publish "$stage" "$WORKER_LOST_STATUS" worker_lost '' "process tree: stage-$stage-tree-lost.json"
  cat "$ROOT/stage-$stage.exit"
}
worker_idle() {
  # A find|sort pipeline under pipefail discards all timestamps if one cache
  # entry vanishes during setup. Keep partial progress through these races.
  python3 "$SESSION_ROOT/live/session.py" idle "$ROOT"
}
worker_stall() {
  # The driver found no progress: keep the hung process tree as evidence before
  # it stops the stage. Stopping goes through the worker's signal handler.
  local stage=$1 idle=$2 limit=$3 pid=0
  [ ! -f "$ROOT/worker.json" ] || pid=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["pid"])' "$ROOT/worker.json")
  if [[ $pid =~ ^[0-9]+$ ]] && ((pid > 1)); then
    worker_py snapshot "$EVIDENCE/stage-$stage-tree-stall.json" "$pid" stalled
  fi
  record WORKER "$stage" invalid "No progress for ${idle}s (limit ${limit}s); the driver stopped the stage. Outcome unknown, not an observed engine failure; process tree: stage-$stage-tree-stall.json"
}
# END worker supervision
# shellcheck source=/dev/null
. "$HERE/ab.sh"
# shellcheck source=/dev/null
. "$HERE/cd.sh"
# shellcheck source=/dev/null
. "$HERE/e.sh"
case ${1:-} in
  library) ;;
  init) session init "$RELEASE_VERSION" "$WITH_INSTALL" "$MAX_SECONDS" "$WITH_ADOPT" "${SESSION_MODE:-full}"; session verify ;;
  next) session next ;;
  export) session export ;;
  retry)
    [ "$(session next)" = "$2" ] || exit 1
    if python3 "$HERE/session.py" pid-alive "$ROOT/worker.json"; then echo 'worker still running' >&2; exit 1; fi
    rm -f "$ROOT/stage-$2.pending" "$ROOT/stage-$2.exit" ;;
  launch)
    stage=$2
    [[ $stage =~ ^(setup|a-old-before|a-old-after|a-upgrade|a-new-after|a-adopt-before|a-adopt-after|b|c|d|e)$ ]] || exit 2
    [ "$(session next)" = "$stage" ] || exit 1
    if [ -f "$ROOT/stage-$stage.exit" ]; then cat "$ROOT/stage-$stage.exit"; exit; fi
    if python3 "$HERE/session.py" pid-alive "$ROOT/worker.json"; then echo running; exit; fi
    if [ -f "$ROOT/stage-$stage.pending" ]; then echo 'interrupted stage: resume with explicit --resume-stage after inspecting collected evidence' >&2; exit 1; fi
    worker_spawn "$stage"
    echo running ;;
  execute) worker_execute "$2" ;;
  status) worker_status "$2" ;;
  idle) worker_idle ;;
  stall) worker_stall "$2" "$3" "$4" ;;
  complete) session complete "$2" ;;
  arm)
    if python3 "$HERE/session.py" pid-alive "$ROOT/role.json"; then echo 'role still running: reboot refused' >&2; exit 1; fi
    if [ -n "$(nvidia-smi --query-compute-apps=pid --format=csv,noheader)" ]; then echo 'GPU processes remain: reboot refused' >&2; exit 1; fi
    session arm ;;
  reboot) session verify; sudo -n systemctl reboot ;;
  resume) python3 "$HERE/reboot.py" ssh-ready "$EVIDENCE"; session resume; session export ;;
  quiesce) python3 "$HERE/session.py" stop-worker "$ROOT/worker.json" ;;
  purge)
    if python3 "$HERE/session.py" pid-alive "$ROOT/worker.json"; then echo 'worker running: cleanup refused' >&2; exit 1; fi
    BIN=$RELEASE_BIN
    if python3 "$HERE/session.py" pid-alive "$ROOT/role.json"; then cli drain standalone; role_down; fi
    if python3 "$HERE/session.py" pid-alive "$SESSION_ROOT/d/role.json"; then
      (ROOT=$SESSION_ROOT/d; BIN=$INSTALL_BIN; cli drain standalone; role_down)
    fi
    cleanup_c
    cleanup_e
    if [ -n "$(nvidia-smi --query-compute-apps=pid --format=csv,noheader)" ]; then echo 'GPU processes remain: cleanup refused' >&2; exit 1; fi
    session manifest-check
    session export
    # Driver already copied final evidence before it asks for this deletion.
    cd "$ORIGINAL_HOME"
    rm -rf -- "$SESSION_ROOT"
    [ ! -e "$SESSION_ROOT" ] && printf 'CLEANUP_OK private root absent; ephemeral namespaces exited; no system packages or drivers changed\n' ;;
  *) echo 'unknown internal action' >&2; exit 2 ;;
esac
