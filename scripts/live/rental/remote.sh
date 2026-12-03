#!/usr/bin/env bash
# Internal remote entry point. run.sh owns SSH, deadlines, collection and reboots.
set -euo pipefail
umask 077
HERE=$(cd "$(dirname "$0")" && pwd)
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
export MODEL_REPO=Qwen/Qwen3-0.6B MODEL_REV=c1899de289a04d12100db370d81485cdf75e47ca
export MODEL_PATH=$ROOT/models/qwen
BIN=$OLD_BIN
# Stable session-wide compiler environment, also inherited by scoped roles.
export CUDA_HOME=$SESSION_ROOT/cuda
export PATH=$SESSION_ROOT/cuda/bin:$SESSION_ROOT/cuda-env/bin:$PATH
export LD_LIBRARY_PATH=$SESSION_ROOT/cuda/lib64${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
export SESSION_PYTHON=$SESSION_ROOT/cuda-env/bin/python3
mkdir -p "$ROOT/home" "$ROOT/home/run" "$ROOT/tmp" "$ROOT/cache" "$ROOT/results" "$ROOT/config"
session() { python3 "$SESSION_ROOT/live/session.py" "$1" "$SESSION_ROOT" "${@:2}"; }
cli() { "$BIN" --config "$ROOT/config/standalone.yaml" --state-dir "$ROOT/state" "$@"; }
record() { session record "$@"; }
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
  kill -TERM "$pid"
  for n in {1..90}; do
    if ! python3 "$SESSION_ROOT/live/session.py" pid-alive "$ROOT/role.json"; then rm -f "$ROOT/role.json"; return; fi
    sleep 1
  done
  echo 'role did not stop cleanly; refusal to reboot or delete state' >&2
  return 1
}
ready() {
  local name=$1 label=$2 expected=${3:-ready} n
  for ((n=0; n<120; n++)); do
    if cli status deployment "$name" --format json >"$EVIDENCE/$label-status.json" 2>"$EVIDENCE/$label-status-error.txt"; then
      if python3 - "$EVIDENCE/$label-status.json" "$expected" <<'PY'
import json, os, sys
sys.path.insert(0, os.environ["SESSION_ROOT"] + "/live")
import session
raise SystemExit(0 if session.state_matches(json.load(open(sys.argv[1])), sys.argv[2].lower()) else 1)
PY
      then cli status deployment "$name" >"$EVIDENCE/$label-status.txt"; return; fi
    fi
    sleep 5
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
  local file=$1 name=$2 engine=$3 model=$4
  python3 - "$file" "$name" "$engine" "$model" <<'PY'
import json, sys
json.dump(dict(name=sys.argv[2], engine=sys.argv[3], model=sys.argv[4],
               residency='restart_only', engine_config=dict(context_length=2048)), open(sys.argv[1], 'w'), indent=2)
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
stage_setup() {
  local version archive
  [ "$(uname -m)" = x86_64 ] || { echo 'x86_64 required'; return 1; }
  python3 "$SESSION_ROOT/live/probe.py" preflight "$SESSION_ROOT" >"$EVIDENCE/image-preflight.json"
  for version in 0.1.12 0.2.0 "$RELEASE_VERSION"; do
    [ -x "$ROOT/installs/$version/bin/capyctl" ] && continue
    archive=$ROOT/assets/$version
    python3 "$HERE/session.py" assets-check "$archive" "$version" >"$EVIDENCE/capyctl-$version-assets.sha256"
    PREFIX="$ROOT/installs/$version" CAPYCTL_INSTALL_BASE_URL="file://$archive" \
      sh "$archive/install.sh" --version "$version"
    cp "$ROOT/installs/$version/share/capyctl/BUILDINFO" "$EVIDENCE/capyctl-$version-BUILDINFO.txt"
    "$ROOT/installs/$version/bin/capyctl" version >"$EVIDENCE/capyctl-$version-version.txt"
    sha256sum "$ROOT/installs/$version/bin/capyctl" >"$EVIDENCE/capyctl-$version.sha256"
  done
  mkdir -p "$ROOT/tools"
  (cd "$ROOT/assets"; sha256sum -c uv-x86_64-unknown-linux-gnu.tar.gz.sha256)
  tar -xzf "$ROOT/assets/uv-x86_64-unknown-linux-gnu.tar.gz" -C "$ROOT/tools" --strip-components=1 uv-x86_64-unknown-linux-gnu/uv
  "$ROOT/tools/uv" --version >"$EVIDENCE/uv-version.txt"
  sha256sum "$ROOT/tools/uv" >"$EVIDENCE/uv.sha256"
  setup_toolkit
  if [ ! -f "$EVIDENCE/sglang-environment-complete.txt" ]; then
    "$ROOT/tools/uv" venv --python 3.12.12 --managed-python --seed "$SG_ENV"
    "$ROOT/tools/uv" pip install --python "$SG_ENV/bin/python3" --prerelease=allow 'sglang==0.5.21'
    fingerprint "$SG_ENV" sglang
    printf 'complete\n' >"$EVIDENCE/sglang-environment-complete.txt"
  fi
  "$SG_ENV/bin/python3" - "$MODEL_REPO" "$MODEL_REV" "$MODEL_PATH" <<'PY'
from huggingface_hub import snapshot_download
import sys
snapshot_download(sys.argv[1], revision=sys.argv[2], local_dir=sys.argv[3], token=False)
PY
  python3 "$SESSION_ROOT/live/session.py" snapshot "$MODEL_PATH" >"$EVIDENCE/model-files.json"
  nvidia-smi --query-gpu=name,uuid,pci.bus_id,driver_version,memory.total,compute_cap --format=csv >"$EVIDENCE/gpu.txt"
  record SETUP complete pass 'Published checksum-verified binaries, pinned model and fresh SGLang environment'
}
# shellcheck source=/dev/null
. "$HERE/ab.sh"
# shellcheck source=/dev/null
. "$HERE/cd.sh"
case ${1:-} in
  init) session init "$RELEASE_VERSION" "$WITH_INSTALL" "$MAX_SECONDS" "$WITH_ADOPT"; session verify ;;
  next) session next ;;
  export) session export ;;
  retry)
    [ "$(session next)" = "$2" ] || exit 1
    if python3 "$HERE/session.py" pid-alive "$ROOT/worker.json"; then echo 'worker still running' >&2; exit 1; fi
    rm -f "$ROOT/stage-$2.pending" "$ROOT/stage-$2.exit" ;;
  launch)
    stage=$2
    [[ $stage =~ ^(setup|a-old-before|a-old-after|a-upgrade|a-new-after|a-adopt-before|a-adopt-after|b|c|d)$ ]] || exit 2
    [ "$(session next)" = "$stage" ] || exit 1
    if [ -f "$ROOT/stage-$stage.exit" ]; then cat "$ROOT/stage-$stage.exit"; exit; fi
    if python3 "$HERE/session.py" pid-alive "$ROOT/worker.json"; then echo running; exit; fi
    if [ -f "$ROOT/stage-$stage.pending" ]; then echo 'interrupted stage: resume with explicit --resume-stage after inspecting collected evidence' >&2; exit 1; fi
    : >"$ROOT/stage-$stage.pending"
    nohup setsid timeout --kill-after=15 2700 bash "$HERE/remote.sh" execute "$stage" >"$EVIDENCE/stage-$stage.log" 2>&1 </dev/null &
    python3 "$HERE/session.py" pid-record "$ROOT/worker.json" "$!"
    echo running ;;
  execute)
    stage=$2
    set +e
    (set -e; "stage_${stage//-/_}")
    rc=$?
    printf '%s\n' "$rc" >"$ROOT/stage-$stage.exit"
    exit "$rc" ;;
  status)
    if [ -f "$ROOT/stage-$2.exit" ]; then cat "$ROOT/stage-$2.exit";
    elif python3 "$HERE/session.py" pid-alive "$ROOT/worker.json"; then echo running;
    else echo 'worker disappeared without completion' >&2; exit 1; fi ;;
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
    if [ -n "$(nvidia-smi --query-compute-apps=pid --format=csv,noheader)" ]; then echo 'GPU processes remain: cleanup refused' >&2; exit 1; fi
    session manifest-check
    session export
    # Driver already copied final evidence before it asks for this deletion.
    cd "$ORIGINAL_HOME"
    rm -rf -- "$SESSION_ROOT"
    [ ! -e "$SESSION_ROOT" ] && printf 'CLEANUP_OK private root absent; ephemeral namespaces exited; no system packages or drivers changed\n' ;;
  *) echo 'unknown internal action' >&2; exit 2 ;;
esac
