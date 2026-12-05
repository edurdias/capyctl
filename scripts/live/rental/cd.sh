#!/usr/bin/env bash
# Sourced by remote.sh. No provider, firewall, package, user or driver operations.

cd_json() {
    # CLI success JSON is unwrapped; tolerate its documented result envelope too.
    jq -er --arg key "$2" '[.. | objects | select(has($key)) | .[$key] | select(. != null)] | first' "$1"
}

cd_capture() {
    # Only explicit harness argv: never environment dumps, credentials, or
    # engine argv. Installer-internal commands remain in the retained preview.
    { printf '# %q\n' "$1"; printf '%q ' "${@:2}"; printf '\n'; } >>"$EVIDENCE/cd-commands.sh"
    capture "$@"
}

cd_scope() {
    ROOT=$1
    export ROOT HOME="$ROOT/home" XDG_CONFIG_HOME="$ROOT/home/config"
    export XDG_DATA_HOME="$ROOT/home/data" XDG_STATE_HOME="$ROOT/home/state"
    export XDG_CACHE_HOME="$ROOT/home/cache" XDG_RUNTIME_DIR="$ROOT/home/run"
    export HF_HOME="$ROOT/home/cache/huggingface" TORCH_HOME="$ROOT/home/cache/torch"
    export TRITON_CACHE_DIR="$ROOT/home/cache/triton" CUDA_CACHE_PATH="$ROOT/home/cache/cuda"
    export TMPDIR="$ROOT/tmp" UV_CACHE_DIR="$ROOT/home/cache/uv"
    mkdir -p "$ROOT/config" "$ROOT/state" "$HOME" "$XDG_RUNTIME_DIR" "$TMPDIR"
    chmod 700 "$ROOT" "$HOME" "$XDG_RUNTIME_DIR" "$TMPDIR"
}

cd_c_environment() {
    # sudo deliberately starts with an empty environment. Do not carry tokens,
    # shell startup hooks or the invoking host's Python configuration across it.
    local key
    CD_C_ENV=()
    for key in SESSION_ROOT SESSION_PYTHON ORIGINAL_HOME ROOT EVIDENCE \
        OLD_BIN NEW_BIN RELEASE_BIN INSTALL_BIN SG_ENV VLLM_ENV SG_ADOPT_ENV \
        MODEL_REPO MODEL_REV MODEL_PATH UPGRADE_VERSION RELEASE_VERSION \
        HOME XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME XDG_CACHE_HOME XDG_RUNTIME_DIR \
        TMPDIR UV_CACHE_DIR UV_PYTHON_INSTALL_DIR HF_HOME TORCH_HOME TRITON_CACHE_DIR \
        CUDA_CACHE_PATH CUDA_HOME PATH LD_LIBRARY_PATH CAPYCTL_MODELS_ROOT CAPYCTL_MODEL_SOURCES_ROOT \
        CD_C_UID CD_C_GID CD_C_GROUPS CD_C_HOST_NETNS CD_C_PATH; do
        [[ ! -v $key ]] || CD_C_ENV+=("$key=${!key}")
    done
}

cd_c_namespace_exec() {
    local -a drop=()
    cd_c_environment
    case $CD_C_PATH in
        userns)
            unshare --user --map-current-user --net bash -c \
                'set -e; ip link set lo up; exec "$@"' rental-netns \
                env -i "${CD_C_ENV[@]}" "$@"
            ;;
        sudo-setpriv|sudo-user)
            if [[ $CD_C_PATH == sudo-setpriv ]]; then
                drop=(setpriv --reuid "$CD_C_UID" --regid "$CD_C_GID" --groups "$CD_C_GROUPS")
            else
                # sudo initializes the target account's groups. Verification
                # below refuses execution if they differ from the caller's.
                drop=(sudo -n -u "#$CD_C_UID" -g "#$CD_C_GID" --)
            fi
            # sudo is OUTSIDE strace; no traced setuid transition can suppress
            # its elevation. Only loopback initialization executes as root.
            sudo -n -- unshare --net bash -c \
                'set -e; ip link set lo up; exec "$@"' rental-netns \
                "${drop[@]}" env -i "${CD_C_ENV[@]}" "$@"
            ;;
        *) return 1 ;;
    esac
}

cd_c_verify() {
    "${SESSION_PYTHON:?managed Python required}" - <<'PY'
import json, os
assert os.getuid() == os.geteuid() == int(os.environ['CD_C_UID']) != 0, 'original UID not restored'
assert os.getgid() == os.getegid() == int(os.environ['CD_C_GID']), 'original GID not restored'
assert set(os.getgroups()) | {os.getgid()} == set(map(int, os.environ['CD_C_GROUPS'].split(','))), 'original groups not restored'
assert os.readlink('/proc/self/ns/net') != os.environ['CD_C_HOST_NETNS'], 'still in host network namespace'
print(json.dumps({'path_used': os.environ['CD_C_PATH'], 'verified_original_uid': os.getuid(), 'verified_original_gid': os.getgid(), 'verified_original_groups': sorted(set(os.getgroups()) | {os.getgid()}), 'netns_differs_from_host': True}))
PY
}

cd_c_select_namespace() {
    local runner=$1 candidate
    export CD_C_UID CD_C_GID CD_C_GROUPS CD_C_HOST_NETNS CD_C_PATH
    CD_C_UID=$(id -u)
    CD_C_GID=$(id -g)
    CD_C_GROUPS=$(id -G | tr ' ' '\n' | sort -nu | paste -sd,)
    CD_C_HOST_NETNS=$(readlink /proc/self/ns/net)
    [[ $CD_C_UID != 0 ]] || return 1
    CD_C_PATH=userns
    if cd_capture c-probe-userns cd_c_namespace_exec bash "$runner" probe; then return 0; fi
    command -v sudo >/dev/null || return 1
    candidate=sudo-user
    if command -v setpriv >/dev/null; then candidate=sudo-setpriv; fi
    CD_C_PATH=$candidate
    cd_capture "c-probe-$candidate" cd_c_namespace_exec bash "$runner" probe
}

cd_c_trace() {
    local engine=$1 offline=$2 runner=$3
    cd_scope "$SESSION_ROOT/c/$engine-$offline"
    cd_capture "c-$engine-$offline-identity" cd_c_verify
    # This PID becomes strace via exec and survives the arm shell while any
    # traced engine descendants remain. Never journal a root sudo supervisor.
    "$SESSION_PYTHON" - "$ROOT/namespace.json" "$BASHPID" <<'PY'
import json, os, sys
from pathlib import Path
manifest = Path(sys.argv[1])
pid = int(sys.argv[2])
start = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
manifest.with_name('cleanup.json').unlink(missing_ok=True)
manifest.write_text(json.dumps({'boot': Path('/proc/sys/kernel/random/boot_id').read_text().strip(), 'netns': os.readlink('/proc/self/ns/net'), 'uid': os.getuid(), 'path_used': os.environ['CD_C_PATH'], 'verified_original_uid': os.getuid(), 'members': [{'pid': pid, 'start': start}]}))
PY
    # Keep one independently verifiable user-owned anchor across worker process
    # group cancellation. It holds only this anonymous namespace and is removed
    # by cleanup_c, including when strace/arm shells have already been killed.
    rm -f "$ROOT/guardian.ready"
    # Reparent the anchor before exec: strace waits for pre-existing children
    # too, even untraced ones. Keeping it as our child stalls every arm until
    # the outer worker timeout, before capture can record the arm's status.
    (
    setsid "$SESSION_PYTHON" - "$ROOT/namespace.json" <<'PY' >"$ROOT/guardian.log" 2>&1 &
import json, os, signal, sys
from pathlib import Path
manifest = Path(sys.argv[1])
data = json.loads(manifest.read_text())
pid = os.getpid()
start = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
data['members'].append({'pid': pid, 'start': start})
manifest.with_suffix('.new').write_text(json.dumps(data))
manifest.with_suffix('.new').replace(manifest)
manifest.with_name('guardian.ready').touch()
# A lost worker must not retain even this private namespace indefinitely.
signal.alarm(4 * 60 * 60)
while True:
    signal.pause()
PY
    )
    local attempt
    for ((attempt=0; attempt<50; attempt++)); do
        [[ ! -f $ROOT/guardian.ready ]] || break
        sleep .1
    done
    [[ -f $ROOT/guardian.ready ]] || return 1
    exec strace -ff -qq -s 256 \
        -e trace=socket,connect,sendto,sendmsg,sendmmsg -e raw=sendto,sendmsg,sendmmsg \
        -o "$EVIDENCE/c-$engine-$offline-connect" bash "$runner" arm "$engine" "$offline"
}

cleanup_c() {
    # Only verified original-user processes are ours. sudo's supervisor stays
    # in the host namespace; namespace initialization execs the dropped user.
    "${SESSION_PYTHON:?managed Python required}" - "$SESSION_ROOT/c" <<'PY'
import glob, json, os, signal, sys, time
from pathlib import Path
root = Path(sys.argv[1])
boot = Path('/proc/sys/kernel/random/boot_id').read_text().strip()
failed = False
for manifest in root.glob('*/namespace.json'):
    data = json.loads(manifest.read_text())
    cleanup = manifest.parent / 'cleanup.json'
    if cleanup.exists() and json.loads(cleanup.read_text()).get('removed'):
        continue
    if data['boot'] != boot:
        (manifest.parent / 'cleanup.json').write_text(json.dumps({'removed': True, 'reason': 'previous_boot'}))
        continue
    inode = data['netns']
    if inode == os.readlink('/proc/self/ns/net'):
        # Every process of this user would be a "member": never signal them.
        raise RuntimeError('namespace manifest names the cleanup process\'s own network namespace')
    if data.get('uid', os.getuid()) != os.getuid():
        raise RuntimeError('namespace manifest belongs to another user')
    recorded = {entry['pid']: entry['start'] for entry in data.get('members', [])}
    def members():
        found = []
        for name in glob.glob('/proc/[0-9]*/ns/net'):
            try:
                pid = int(name.split('/')[2])
                if os.stat('/proc/' + str(pid)).st_uid != os.getuid():
                    continue
                if os.readlink(name) == inode:
                    stat = Path('/proc/' + str(pid) + '/stat').read_text().rsplit(')', 1)[1].split()
                    found.append((pid, stat[19]))
            except (FileNotFoundError, ProcessLookupError):
                continue
            except PermissionError:
                pid = int(name.split('/')[2])
                if pid in recorded:
                    try:
                        start = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
                    except (FileNotFoundError, ProcessLookupError):
                        continue
                    if start == recorded[pid]:
                        raise RuntimeError('cannot inspect a recorded namespace process')
                # An unrelated inaccessible process is not evidence that it
                # belongs to this namespace, even when it has the same UID.
        return found
    observed = members()
    known = {(entry['pid'], entry['start']) for entry in data.get('members', [])}
    if observed and not known.intersection(observed):
        # An inode can be reused after the original namespace disappears.
        # Without a surviving recorded process identity it is not ours to kill.
        cleanup.write_text(json.dumps({'removed': False, 'reason': 'no_verified_owner', 'remaining_pids': [p for p, _ in observed]}))
        failed = True
        continue
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for pid, start in members():
            # Verified members only; never init, never ourselves, never a group or -1.
            if pid <= 1 or pid == os.getpid():
                continue
            try:
                current = Path('/proc/' + str(pid) + '/stat').read_text().rsplit(')', 1)[1].split()[19]
                if current == start and os.readlink('/proc/' + str(pid) + '/ns/net') == inode:
                    os.kill(pid, sig)
            except (FileNotFoundError, ProcessLookupError):
                pass
        deadline = time.monotonic() + 5
        while members() and time.monotonic() < deadline:
            time.sleep(.1)
        if not members():
            break
    remaining = members()
    (manifest.parent / 'cleanup.json').write_text(json.dumps({'removed': not remaining, 'remaining_pids': [p for p, _ in remaining]}))
    failed |= bool(remaining)
sys.exit(1 if failed else 0)
PY
}

cd_c_run_arm() {
    # A terminal arm marker separates the observation from strace's wait for
    # descendants. Stop verified trace leftovers within five seconds of that
    # marker, not at the outer arm cap.
    local arm=$1 engine=$2 offline=$3 runner=$4 limit=${C_ARM_SECONDS:-900} pid started=$SECONDS rc=0 grace finished=-1
    local terminal=$SESSION_ROOT/c/$engine-$offline/arm.exit
    rm -f "$terminal" "$terminal.partial"
    cd_capture "$arm-run" cd_c_namespace_exec bash "$runner" trace "$engine" "$offline" "$runner" &
    pid=$!
    while kill -0 "$pid" 2>/dev/null; do
        if [[ -f $terminal ]] && (( finished < 0 )); then finished=$SECONDS; fi
        if (( finished >= 0 && SECONDS - finished >= 5 || SECONDS - started >= limit )); then
            if (( finished >= 0 )); then
                record C "$engine-$offline-trace-tail" observed 'Arm observation and role shutdown finished; ending traced namespace leftovers after five seconds'
            else
                record C "$engine-$offline" invalid "Arm did not finish within ${limit}s; stopped through verified namespace cleanup; no inferred pass"
            fi
            cleanup_c || :
            for ((grace = 0; grace < 30; grace++)); do
                kill -0 "$pid" 2>/dev/null || break
                sleep 1
            done
            if kill -0 "$pid" 2>/dev/null; then return 124; fi
            break
        fi
        sleep 1
    done
    wait "$pid" || rc=$?
    if [[ -f $terminal ]]; then
        rc=$(<"$terminal")
        [[ $rc =~ ^[0-9]+$ ]] && (( rc <= 255 )) || return 1
    fi
    return "$rc"
}

cd_c_arm_finish() {
    local rc=$1 name=$2 arm=$3 deployed=$4
    trap - EXIT
    # Once only, and bounded: a broken checker must not burn another ten
    # minutes in the EXIT trap. Parent cleanup_c ends verified leftovers.
    if (( deployed )); then
        if ! { cd_capture "$arm-stop" cli stop deployment "$name" &&
            ready "$name" "$arm-stopped" stopped 6; }; then
            record C "$arm-stop" invalid 'Observation finished, but normal stop did not settle within 30 seconds; parent namespace cleanup follows'
            rc=1
        fi
    fi
    role_down || rc=1
    printf '%s\n' "$rc" >"$ROOT/arm.exit.partial"
    mv "$ROOT/arm.exit.partial" "$ROOT/arm.exit"
    exit "$rc"
}

cd_c_write_runner() {
    # Source original text. `declare -f` on the rental's Bash changed a
    # conditional heredoc into Python containing shell statements.
    # shellcheck disable=SC2016
    printf '%s\n' '#!/usr/bin/env bash' \
        '. "$SESSION_ROOT/live/remote.sh" library' \
        'case $1 in probe) cd_c_verify ;; trace) shift; cd_c_trace "$@" ;; arm) shift; cd_c_arm "$@" ;; *) exit 2 ;; esac' >"$1"
    chmod 700 "$1"
}

cd_c_arm() (
    set -Eeuo pipefail
    local engine=$1 offline=$2 arm="c-$1-$2" name="offline-$1-$2" profile="offline-$1-$2" deployed=0
    cd_scope "$SESSION_ROOT/c/$engine-$offline"
    # Per-arm subshell intentionally selects its binary; the parent is unchanged.
    # shellcheck disable=SC2030
    export BIN=$RELEASE_BIN
    trap 'cd_c_arm_finish "$?" "$name" "$arm" "$deployed"' EXIT
    # Loopback was brought up before dropping namespace capabilities/root.
    # Prove the exact arm's boundary before launching any role or engine.
    cd_capture "$arm-identity" cd_c_verify
    cd_capture "$arm-links" ip -j address show
    cd_capture "$arm-routes" ip -j route show table all
    cd_capture "$arm-routes6" ip -j -6 route show table all
    cd_capture "$arm-boundary" "$SESSION_PYTHON" - "$EVIDENCE/$arm-links.out" "$EVIDENCE/$arm-routes.out" "$EVIDENCE/$arm-routes6.out" <<'PY'
import json, sys
links, routes, routes6 = (json.load(open(path)) for path in sys.argv[1:])
assert len(links) == 1 and links[0]['ifname'] == 'lo', 'external interface present'
assert 'UP' in links[0]['flags'], 'loopback is down'
assert all(route.get('dev') == 'lo' and route.get('type', 'unicast') in ('local', 'broadcast', 'unicast') for route in routes + routes6), 'external route present'
print('only active loopback and local routes; no external interface or route')
PY
    if ! cd_capture "$arm-gpu" nvidia-smi --query-gpu=index,name,memory.total --format=csv,noheader; then
        record C "$engine-$offline" blocked 'GPU/NVML unavailable inside the namespace; no offline startup claim'
        return 1
    fi
    # Prove both loopback availability and that a public connection is denied.
    cd_capture "$arm-denial" "$SESSION_PYTHON" - <<'PY'
import errno, socket
with socket.socket() as listener:
    listener.bind(('127.0.0.1', 0))
    listener.listen()
    with socket.create_connection(listener.getsockname(), timeout=2):
        conn, _ = listener.accept()
        conn.close()
try:
    with socket.create_connection(('192.0.2.1', 443), timeout=2):
        raise SystemExit('unexpected outbound connectivity')
except OSError as error:
    print('loopback reachable; outbound denied:', error.errno)
    assert error.errno in (errno.ENETUNREACH, errno.EHOSTUNREACH, errno.EACCES, errno.EPERM), error
PY
    # As in A/B, engine add detects the inherited CUDA_HOME and records
    # cuda_home. PATH, LD_* and the offline switches are reserved profile env.
    unset HF_HUB_OFFLINE TRANSFORMERS_OFFLINE
    if [[ $offline == on ]]; then
        export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1
    fi
    if [[ $engine == sglang && $offline == on ]]; then
        record C "$engine-$offline-switches" observed 'Switches requested on the host but not forwarded to the engine by 0.2.1: HF_HUB_OFFLINE and TRANSFORMERS_OFFLINE are set in the role environment, but the SGLang launcher builds the engine environment without them (v0.2.1:crates/capyctl-adapters/src/sglang/args.rs:238-302 and sglang/initialize.rs:229-274). The only denial of the network in this arm is the namespace, so it is not an effective engine-switch comparison.'
    elif [[ $engine == vllm ]]; then
        record C "$engine-$offline-switches" observed "Host switches=$offline; v0.2.1:crates/capyctl-adapters/src/vllm/initialize.rs:34-39,95-99 explicitly forwards them. Startup remains a live observation."
    fi
    role_up
    local env_path=$SG_ENV
    [[ $engine != vllm ]] || env_path=$VLLM_ENV
    cd_capture "$arm-add" cli engine add "$env_path" --name "$profile"
    write_deployment "$ROOT/deployment.json" "$name" "$profile" "$MODEL_PATH"
    cd_capture "$arm-deploy" cli deploy model --file "$ROOT/deployment.json"
    deployed=1
    cd_capture "$arm-before-start" cli status deployment "$name" --format json
    # A newly deployed fixture is stopped. The model is a complete, already
    # fetched local snapshot; no online warm start contaminates this arm.
    local started=0
    cd_capture "$arm-start" cli start deployment "$name" --wait || started=$?
    evidence "$arm" "$name" || :
    cd_capture "$arm-process-map" "$SESSION_PYTHON" - "$ROOT/namespace.json" <<'PY'
import glob, json, os, sys
from pathlib import Path
manifest = Path(sys.argv[1])
data = json.loads(manifest.read_text())
namespace = data['netns']
rows = []
for entry in glob.glob('/proc/[0-9]*/ns/net'):
    try:
        pid = int(entry.split('/')[2])
        if os.stat(f'/proc/{pid}').st_uid != data['uid']:
            continue
        if os.readlink(entry) != namespace:
            continue
        status = dict(line.split(':', 1) for line in Path(f'/proc/{pid}/status').read_text().splitlines() if ':' in line)
        start = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
        rows.append({'pid': pid, 'start': start, 'ppid': int(status['PPid']), 'name': status['Name'].strip(), 'executable': os.readlink(f'/proc/{pid}/exe')})
    except (FileNotFoundError, PermissionError, ProcessLookupError):
        pass
print(json.dumps(rows))
data['members'] = list({(item['pid'], item['start']): item for item in data['members'] + [{'pid': row['pid'], 'start': row['start']} for row in rows]}.values())
manifest.with_suffix('.new').write_text(json.dumps(data))
manifest.with_suffix('.new').replace(manifest)
PY
    local ready_rc=0
    # start --wait already observed a terminal initialize outcome. One fresh
    # status check suffices; do not turn a checker error into a ten-minute wait.
    if (( started == 0 )); then
        ready "$name" "$arm-ready" ready 1 || ready_rc=$?
        case $ready_rc in
            0)
                if chat "$name" "$arm-chat"; then
                    record C "$engine-$offline" observed 'Ready/chat succeeded with network denied; inspect connect traces for attempts; not a universal offline qualification'
                else
                    record C "$engine-$offline" observed 'Ready under denial; authenticated canary failed'
                fi ;;
            1) record C "$engine-$offline" observed 'Start exited 0 but the fresh status was not Ready; inspect the captured state' ;;
            *) record C "$engine-$offline" invalid "Runner status checker failed (exit=$ready_rc); this is not an engine startup failure" ;;
        esac
    else
        record C "$engine-$offline" observed "Start failed under network denial; start exit=$started; inspect logs and connect traces"
    fi
)

stage_c() (
    set -uo pipefail
    mkdir -p "$SESSION_ROOT/c"
    trap 'cleanup_c' EXIT
    local engine offline arm rc runner vllm_ready=1
    runner="$SESSION_ROOT/c/netns-runner.sh"
    cd_c_write_runner "$runner"
    local namespace_ready=1
    if ! command -v strace >/dev/null || ! command -v unshare >/dev/null || ! command -v ip >/dev/null || ! command -v setsid >/dev/null; then
        namespace_ready=0
    elif ! cd_c_select_namespace "$runner"; then
        namespace_ready=0
    fi
    if ! cd_capture c-vllm-environment ensure_vllm_environment; then
        vllm_ready=0
    fi
    for engine in sglang vllm; do
        for offline in off on; do
            arm="c-$engine-$offline"
            mkdir -p "$SESSION_ROOT/c/$engine-$offline"
            if [[ $engine == vllm && $vllm_ready == 0 ]]; then
                record C "$engine-$offline" blocked 'Pinned vLLM environment preparation failed; SGLang observations remain independent'
                continue
            fi
            if (( ! namespace_ready )); then
                record C "$engine-$offline" blocked 'No verified loopback-only anonymous namespace path: unprivileged probe and passwordless-sudo fallback unavailable; no host policy changes attempted'
                continue
            fi
            # Persist intent BEFORE anonymous namespace creation. The namespace
            # itself is manifested inside the child before role startup.
            printf '%s\n' "anonymous network namespace via $CD_C_PATH; loopback only; original UID/GID/groups verified; undo by verified process exit; no host firewall/routes/accounts" >"$SESSION_ROOT/c/$engine-$offline/mutations.txt"
            rc=0
            # Raw send arguments expose pointers/counts, never request buffers
            # or engine keys; include unconnected UDP/DNS attempts too.
            if ! manifest_namespace "$arm"; then
                record C "$engine-$offline" blocked 'Could not record namespace intent in the session cleanup manifest'
                continue
            fi
            cd_c_run_arm "$arm" "$engine" "$offline" "$runner" || rc=$?
            if (( rc != 0 )); then
                if [[ -f $SESSION_ROOT/c/$engine-$offline/namespace.json ]]; then
                    record C "$engine-$offline" observed "Incomplete arm exited $rc; see $arm-run.out; no inferred pass"
                else
                    record C "$engine-$offline" blocked "Network namespace or verified user initialization failed; exit=$rc; see $arm-run.out"
                fi
            fi
            if cleanup_c; then
                record C "$engine-$offline-cleanup" pass 'No remaining process references any created network namespace; no persistent host rule was installed'
            else
                record C "$engine-$offline-cleanup" fail 'Namespace processes remain; stop optional work and run cleanup-c'
                return 1
            fi
        done
    done
    # Observational engine failures never gate the core reboot/upgrade rows.
)

cd_d_snapshot() {
    session install-evidence "$1" >"$EVIDENCE/$2-diagnostics.json"
}

cd_d_poll() {
    local operation=$1 label=$2 expected=$3 state i budget=3750
    [[ $expected != cancelled ]] || budget=60
    local deadline=$((SECONDS + budget))
    for ((i=0; SECONDS<deadline; i++)); do
        cd_capture "$label-$i" cli engine install status "$operation" --format json || {
            cd_d_snapshot "$operation" "$label"
            return 1
        }
        state=$(cd_json "$EVIDENCE/$label-$i.out" state) || return
        cp "$EVIDENCE/$label-$i.out" "$EVIDENCE/$label-final.json"
        case $state in
            installed|failed|cancelled|outcome_unknown|abandoned|uninstalled)
                cd_d_snapshot "$operation" "$label" || return
                [[ $state == "$expected" ]]
                return
                ;;
        esac
        sleep 5
    done
    cd_d_snapshot "$operation" "$label"
    record D "$label" fail "Timeout: status did not reach $expected within the $budget-second polling budget"
    return 1
}

cd_d_negative() {
    local label=$1 code=$2 expected_exit=$3 rc=0 actual
    shift 3
    cd_capture "$label" "$@" || rc=$?
    if (( rc == expected_exit )) && grep -Fq -- "$code" "$EVIDENCE/$label.out"; then
        record D "$label" pass "Real command refused with $code; exit=$rc"
    else
        actual=$(jq -r '.code // .error.code // "unstructured output"' "$EVIDENCE/$label.out" 2>/dev/null) || actual='unstructured output'
        record D "$label" fail "Expected $code refusal with exit=$expected_exit; observed code=$actual exit=$rc; see $label.out"
    fi
    # A refusal probe is evidence, never a gate for subsequent installer rows.
    return 0
}

cd_d_cancel() {
    local spec=$1 digest operation state i active=0
    cd_capture d-cancel-before cli engine installs --format json || return
    cd_capture d-cancel-preview cli engine install --file "$spec" --format json || return
    digest=$(cd_json "$EVIDENCE/d-cancel-preview.out" digest) || return
    operation=$(cd_json "$EVIDENCE/d-cancel-preview.out" operation_id) || return
    printf '%s\n' "$operation" >>"$ROOT/operations"
    cd_capture d-cancel-confirm cli engine install --file "$spec" --confirm "$digest" --yes --format json || return
    for ((i=0; i<600; i++)); do
        cd_capture "d-cancel-active-$i" cli engine install status "$operation" --format json || return
        state=$(cd_json "$EVIDENCE/d-cancel-active-$i.out" state) || return
        case $state in
            downloading|building) active=1; break ;;
            installed|failed|cancelled|outcome_unknown|abandoned) break ;;
        esac
        sleep .1
    done
    cd_capture d-cancel-request cli engine install cancel "$operation" --format json || return
    if (( active )) && cd_d_poll "$operation" d-cancel cancelled; then
        if jq -e '[.. | objects | select(has("charged")) | .charged] | length > 0 and all(. == false)' "$EVIDENCE/d-cancel-final.json" >/dev/null; then
            record D cancel-mid-install pass 'Observed downloading/building, cancelled, worker charge released; retained disk bytes remain explicit in status'
        else
            record D cancel-mid-install fail 'Cancelled but charged status did not prove memory release'
        fi
    else
        record D cancel-mid-install observed 'Incomplete cancellation: no observed active build cancellation; inspect actual terminal outcome, never count preview cancellation as build cancellation'
    fi
    cd_capture d-cancel-after cli engine installs --format json || return
    cd_capture d-cancel-leftovers "$SESSION_PYTHON" - "$XDG_DATA_HOME/capyctl/engine-installs/$operation" <<'PY'
import json, os, sys
from pathlib import Path
root = Path(sys.argv[1])
rows = []
if root.exists():
    for path in sorted(root.rglob('*')):
        st = path.lstat()
        rows.append({'path': str(path.relative_to(root)), 'bytes': st.st_size, 'blocks': st.st_blocks, 'symlink': path.is_symlink()})
print(json.dumps({'retained': root.exists(), 'files': rows}))
PY
}

cd_d_bwrap_available() { [[ -x /usr/bin/bwrap ]]; }

cd_d_userns_policy() {
    local policy=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
    if [[ -r $policy ]]; then cat "$policy"; else printf 'unknown\n'; fi
}

cd_d_sandbox_probe() {
    local probe="$ROOT/sandbox-probe" base rc=0 path policy
    policy=$(cd_d_userns_policy)
    if ! cd_d_bwrap_available; then
        record D strict-sandbox blocked "Image lacks /usr/bin/bwrap; apparmor_restrict_unprivileged_userns=$policy; strict confinement unavailable; no package or namespace-policy changes attempted"
        record D strict-install blocked 'Complete independently pinned interpreter/dependency artifact lock also required; no strict installation attempted'
        return 0
    fi
    if [[ ! -x $SG_ENV/bin/python3 ]]; then
        record D strict-sandbox blocked 'D-only setup has no preinstalled SGLang environment for the optional sandbox probe'
        record D strict-install blocked 'No complete independently pinned interpreter/dependency artifact lock supplied'
        return 0
    fi
    mkdir -p "$probe/build" "$probe/home" "$probe/tmp"
    printf 'read-only input\n' >"$probe/input"
    base=$("$SG_ENV/bin/python3" -c 'import sys; print(sys.base_prefix)') || return
    [[ $base == "$SESSION_ROOT/"* ]] || return 1
    # Match pinned inputs.rs::confine, adding read-only mappings of the real
    # interpreter/installed dependencies instead of inventing a strict lock.
    local -a args=(--unshare-net --unshare-pid --unshare-ipc --unshare-uts
        --die-with-parent --new-session --ro-bind /usr /usr)
    for path in /lib /lib64 /bin /sbin; do
        [[ ! -e $path ]] || args+=(--ro-bind "$path" "$path")
    done
    args+=(--proc /proc --dev /dev --tmpfs /tmp
        --ro-bind "$probe" "$probe" --ro-bind "$SG_ENV" "$SG_ENV"
        --ro-bind "$base" "$base" --bind "$probe/build" "$probe/build"
        --bind "$probe/home" "$probe/home" --bind "$probe/tmp" "$probe/tmp"
        --chdir "$probe" -- "$SG_ENV/bin/python3" -B - "$probe")
    printf '%s\n' 'probe exact installer bwrap namespace/filesystem boundary; private writable build dirs only; undo by command exit' >>"$ROOT/mutations.txt"
    cd_capture d-strict-sandbox env -i PATH=/usr/bin:/bin HOME="$probe/home" \
        /usr/bin/bwrap "${args[@]}" <<'PY' || rc=$?
import errno, importlib.metadata, json, socket, sys
from pathlib import Path
root = Path(sys.argv[1])
assert importlib.metadata.version('sglang') == '0.5.21'
try:
    (root / 'input').write_text('must not be writable')
except OSError as error:
    assert error.errno == errno.EROFS, error
else:
    raise SystemExit('input mount was writable')
(root / 'build' / 'probe').write_text('private build output')
try:
    with socket.create_connection(('192.0.2.1', 443), timeout=2):
        raise SystemExit('outbound network reachable')
except OSError as error:
    assert error.errno in (errno.ENETUNREACH, errno.EHOSTUNREACH), error
print(json.dumps({'sglang': '0.5.21', 'inputs_read_only': True, 'build_writable': True, 'outbound_denied': True}))
PY
    if (( rc == 0 )); then
        record D strict-sandbox pass 'Actual pinned bwrap confinement with real SGLang dependencies: offline/read-only inputs/private writes; not a strict installation or enforced-resource qualification'
    else
        record D strict-sandbox blocked "Actual bwrap confinement probe exit=$rc; inspect refusal; no policy changes attempted"
    fi
    # Full strict execution additionally needs a complete lock with a real
    # HTTPS uncompressed interpreter tar and all runtime/build artifacts.
    record D strict-install blocked 'No complete independently pinned interpreter/dependency artifact lock supplied; sandbox probe is not a strict installation pass'
}

cd_d_cleanup() {
    local rc=$1 operation
    trap - EXIT
    if [[ -f $ROOT/operations ]]; then
        while IFS= read -r operation; do
            cd_d_snapshot "$operation" "d-exit-before-$operation" || :
            cd_capture "d-exit-cancel-$operation" cli engine install cancel "$operation" --format json || :
            cd_d_poll "$operation" "d-exit-settled-$operation" cancelled || :
            cd_d_snapshot "$operation" "d-exit-after-$operation" || :
        done <"$ROOT/operations"
    fi
    if cd_capture d-exit-exists cli status deployment install-canary --format json; then
        cd_capture d-exit-stop cli stop deployment install-canary || :
        ready install-canary d-exit-stopped stopped || :
    fi
    role_down || :
    exit "$rc"
}

cd_d_capacity() (
    cd_scope "$SESSION_ROOT/d-capacity"
    printf 'schema_version: 1\nkind: standalone\nname: rental-capacity\nhost:\n  lmcache: auto\n  resource_policy:\n    memory:\n      system:\n        managed_limit: 1%%\n        free_reserve: 99%%\n' >"$ROOT/config/standalone.yaml"
    trap 'role_down' EXIT
    role_up
    cp "$1" "$ROOT/capacity-description.json"
    cd_capture d-capacity-preview cli engine install --file "$ROOT/capacity-description.json" --format json
    local capacity_digest
    capacity_digest=$(cd_json "$EVIDENCE/d-capacity-preview.out" digest)
    jq '.build.env.OMP_NUM_THREADS = "3"' "$ROOT/capacity-description.json" >"$ROOT/stale-capacity-description.json"
    cd_d_negative d-stale-before-capacity confirmation_stale 2 cli engine install --file "$ROOT/stale-capacity-description.json" --confirm "$capacity_digest" --yes --format json
    cd_d_negative d-capacity-shortage insufficient_memory_headroom 4 cli engine install --file "$ROOT/capacity-description.json" --confirm "$capacity_digest" --yes --format json
    local operation
    operation=$(cd_json "$EVIDENCE/d-capacity-preview.out" operation_id)
    cd_capture d-capacity-cancel cli engine install cancel "$operation" --format json
)

cd_d_harnesses() {
    local node_dir="$SESSION_ROOT/tools/harness-node" npm_dir="$SESSION_ROOT/tools/harness-npm" archive expected log harness rc
    archive=$(jq -r '.node.archive' "$HERE/harness-runtime.json") || return
    expected=$(jq -r '.node.sha256' "$HERE/harness-runtime.json") || return
    printf '%s  %s\n' "$expected" "$SESSION_ROOT/assets/$archive" | sha256sum --check --status || return
    mkdir -p "$node_dir" "$npm_dir" || return
    cd_capture d-harness-node tar -xJf "$SESSION_ROOT/assets/$archive" --strip-components=1 -C "$node_dir" || return
    printf '{"private":true}\n' >"$npm_dir/package.json" || return
    export PATH="$node_dir/bin:$npm_dir/node_modules/.bin:$PATH"
    export npm_config_cache="$ROOT/home/cache/npm" npm_config_userconfig=/dev/null
    local -a packages
    mapfile -t packages < <(jq -r '.packages[]' "$HERE/harness-runtime.json")
    if ! cd_capture d-harness-npm timeout --kill-after=5 900 "$node_dir/bin/npm" install --prefix "$npm_dir" --save-exact --no-audit --no-fund --registry=https://registry.npmjs.org "${packages[@]}"; then
        record D harness-dependencies fail 'Pinned session-private npm installation failed; see full d-harness-npm.out'
        return 1
    fi
    cd_capture d-harness-packages "$node_dir/bin/npm" ls --prefix "$npm_dir" --json --all || return
    cd_capture d-harness-lock sha256sum "$npm_dir/package-lock.json" || return
    cd_capture d-harness-check-sha sha256sum "$SESSION_ROOT/assets/harness-check.py" || return
    log=$(python3 - "$EVIDENCE" <<'PY'
from pathlib import Path
import sys
print(max(Path(sys.argv[1]).glob('role-*.log'), key=lambda path: path.stat().st_mtime))
PY
    ) || return
    for harness in pi omp; do
        rc=0
        cd_capture "d-harness-$harness" /usr/bin/python3 "$SESSION_ROOT/assets/harness-check.py" "$harness" \
            --binary "$npm_dir/node_modules/.bin/$harness" --capyctl "$INSTALL_BIN" --config "$ROOT/config/standalone.yaml" \
            --state-dir "$ROOT/state" --request-log "$log" --evidence-dir "$EVIDENCE" \
            --endpoint http://127.0.0.1:18643/v1 --model install-canary || rc=$?
        cp "$log" "$EVIDENCE/d-harness-$harness-request.log" || return
        if [ "$rc" = 0 ]; then
            record D "harness-$harness" pass "Real harness challenge, correlated routing, key revocation and unrelated settings preservation passed; full result: d-harness-$harness.out" || return
        else
            record D "harness-$harness" fail "Harness check exited $rc; full result: d-harness-$harness.out; no retry or fabricated answer" || return
        fi
    done
}

stage_d() (
    set -Eeuo pipefail
    if [[ ! -x ${INSTALL_BIN:-} ]]; then
        record D optional skip 'No supplied workstation-built feature binary'
        return 0
    fi
    local pinned_file="${BASH_SOURCE[0]%/*}/feature-source-commit" pinned
    pinned=$(<"$pinned_file")
    if [[ ! -f $SESSION_ROOT/bin/install-feature/source-commit ]] || [[ $(<"$SESSION_ROOT/bin/install-feature/source-commit") != "$pinned" ]]; then
        record D provenance blocked 'Feature binary needs the workstation-verified pinned source-commit manifest'
        return 1
    fi
    cd_scope "$SESSION_ROOT/d"
    # D selects an independent binary/state in its own subshell, never C's BIN.
    # shellcheck disable=SC2031
    export BIN=$INSTALL_BIN
    export CAPYCTL_INSTALL_PYTHON_EXECUTABLE="$SG_ENV/bin/python3"
    if [[ ${SESSION_MODE:-full} == continuation-d ]]; then
        export CAPYCTL_INSTALL_PYTHON_EXECUTABLE="$D_ENV/bin/python3"
    fi
    export CAPYCTL_INSTALL_PYTHON_VERSION=3.12.12
    export CAPYCTL_INSTALL_TOOL_DIRECTORIES="$CUDA_HOME/bin:$SESSION_ROOT/cuda-env/bin:/usr/bin:/bin"
    trap 'cd_d_cleanup "$?"' EXIT
    cd_capture d-binary sha256sum "$BIN"
    cd_capture d-version "$BIN" --version
    cd_capture d-python "$CAPYCTL_INSTALL_PYTHON_EXECUTABLE" -c 'import sys; print(sys.version); assert sys.version_info[:3] == (3, 12, 12)'
    local spec="$SESSION_ROOT/scripts/install-description.json"
    [[ -f $spec ]] || spec="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/install-description.json"
    cd_capture d-description sha256sum "$spec"
    cp "$spec" "$ROOT/install-description.json"
    spec="$ROOT/install-description.json"
    local ns_rc=0
    # Disposable namespaces only. No sysctl, cgroup delegation or packages are
    # changed to make strict prerequisites appear available.
    printf '%s\n' 'probe anonymous user+mount+network namespaces; undo by command exit; no persistent namespace or host rule' >"$ROOT/mutations.txt"
    manifest_namespace d-probes
    cd_capture d-user-namespaces unshare --user --map-current-user --mount --net true || ns_rc=$?
    if (( ns_rc == 0 )); then
        record D strict-namespaces observed 'Anonymous namespaces available: probe succeeded; not proof of full strict installer enforcement'
    else
        record D strict-namespaces blocked "Anonymous namespaces unavailable: probe exit=$ns_rc; no host changes attempted"
    fi
    cd_d_sandbox_probe
    cd_d_capacity "$spec"
    role_up
    # A real closed strict description with no lock must refuse; no pretend
    # lock or no-op strict build is substituted for full strict qualification.
    jq '.install.mode = "strict"' "$spec" >"$ROOT/strict-no-lock.json"
    cd_d_negative d-strict-no-lock 'strict mode requires a complete hashed lock' 2 cli engine install --file "$ROOT/strict-no-lock.json" --format json
    # The CLI reports the missing digest as a structured runtime refusal.
    cd_d_negative d-no-digest confirmation_required 2 cli engine install --file "$spec" --yes --format json
    cd_capture d-preview cli engine install --file "$spec" --format json
    local digest operation destination name path
    digest=$(cd_json "$EVIDENCE/d-preview.out" digest)
    operation=$(cd_json "$EVIDENCE/d-preview.out" operation_id)
    destination=$(cd_json "$EVIDENCE/d-preview.out" destination)
    [[ $destination == "$XDG_DATA_HOME/capyctl/engine-installs/"* ]]
    printf '%s\n' "$operation" >>"$ROOT/operations"
    # Never status a pending preview: that abandons its confirmation.
    # Use a real retained digest with changed bytes, not an invented digest
    # whose absence would test I/O lookup rather than stale confirmation.
    jq '.build.env.OMP_NUM_THREADS = "1"' "$spec" >"$ROOT/changed-description.json"
    # The preview's canonical prefixed digest and the accepted bare spelling
    # must both reach changed-input checking rather than fail format parsing.
    cd_d_negative d-stale-returned-digest confirmation_stale 2 cli engine install --file "$ROOT/changed-description.json" --confirm "$digest" --yes --format json
    local bare_digest=${digest#sha256:}
    cd_d_negative d-stale-digest confirmation_stale 2 cli engine install --file "$ROOT/changed-description.json" --confirm "$bare_digest" --yes --format json
    cd_d_negative d-malformed-digest confirmation_required 2 cli engine install --file "$spec" --confirm wrong --yes --format json
    cd_d_negative d-unknown-digest operation_not_found 2 cli engine install --file "$spec" --confirm 0000000000000000000000000000000000000000000000000000000000000000 --yes --format json
    cd_d_negative d-status-unknown operation_not_found 2 cli engine install status 01ARZ3NDEKTSV4RRFFQ69G5FAV --format json
    cd_d_negative d-cancel-unknown operation_not_found 2 cli engine install cancel 01ARZ3NDEKTSV4RRFFQ69G5FAV --format json
    cd_d_negative d-uninstall-unknown operation_not_found 2 cli engine uninstall 01ARZ3NDEKTSV4RRFFQ69G5FAV --format json
    # The pinned service rejects changed bytes before dispatching start. Close
    # that negative-test preview explicitly, then obtain separate fresh consent
    # for the real build; never reuse potentially abandoned preview authority.
    cd_capture d-negative-preview-cancel cli engine install cancel "$operation" --format json ||
        record D d-negative-preview-cancel fail 'Could not cancel the negative-test preview; later independent rows continue'
    cd_capture d-preview-confirmable cli engine install --file "$spec" --format json
    digest=$(cd_json "$EVIDENCE/d-preview-confirmable.out" digest)
    operation=$(cd_json "$EVIDENCE/d-preview-confirmable.out" operation_id)
    destination=$(cd_json "$EVIDENCE/d-preview-confirmable.out" destination)
    [[ $destination == "$XDG_DATA_HOME/capyctl/engine-installs/"* ]]
    printf '%s\n' "$operation" >>"$ROOT/operations"
    if ! cd_capture d-confirm cli engine install --file "$spec" --confirm "$digest" --yes --format json; then
        record D installation fail 'Real installation confirmation was refused; no build started; inspect d-confirm.out'
        return 1
    fi
    if ! cd_d_poll "$operation" d-install installed; then
        cd_d_snapshot "$operation" d-install
        record D installation fail "$(jq -r .summary "$EVIDENCE/d-install-diagnostics.json")"
        return 1
    fi
    jq -e '[.. | objects | select(has("registration_available")) | .registration_available] | any(. == true)' "$EVIDENCE/d-install-final.json" >/dev/null
    cd_capture d-downloaded-artifacts "$SESSION_PYTHON" - "$destination/receipt.complete.json" "$SESSION_ROOT" <<'PY'
import hashlib, json, sys
from pathlib import Path
from urllib.parse import urlsplit, urlunsplit
raw = Path(sys.argv[1]).read_bytes()
receipt = json.loads(raw)
def origin(value):
    if value is None:
        return None
    value = value.replace(sys.argv[2], '/home/me/rental')
    parsed = urlsplit(value)
    if parsed.scheme in ('http', 'https'):
        host = parsed.hostname or ''
        if parsed.port:
            host += ':' + str(parsed.port)
        return urlunsplit((parsed.scheme, host, parsed.path, '', ''))
    return value
inputs = [{key: item.get(key) for key in ('identity', 'expected_sha256', 'observed_sha256', 'hash_coverage')} | {'origin': origin(item['origin'])} for item in receipt['inputs']]
packages = [{key: item.get(key) for key in ('name', 'version', 'sha256')} | {'origin': origin(item.get('origin'))} for item in receipt['installed_packages']]
print(json.dumps({'receipt_sha256': hashlib.sha256(raw).hexdigest(), 'inputs': inputs, 'installed_packages': packages, 'build_log_sha256': receipt['build_log_sha256'], 'result': receipt['result']}))
PY
    name=$(cd_json "$EVIDENCE/d-install-final.json" registration_name)
    path="$destination/venv"
    # Preserve the supplied handoff rather than eval'ing its shell text.
    cd_capture d-handoff cli engine install status "$operation"
    # Same inherited-toolkit registration as the already exercised A/B path.
    cd_capture d-register cli engine add "$path" --name "$name" --format json
    cd_capture d-profile cli engine list --format json
    write_deployment "$ROOT/deployment.json" install-canary "$name" "$MODEL_PATH" 16384
    cd_capture d-deploy cli deploy model --file "$ROOT/deployment.json"
    cd_capture d-start cli start deployment install-canary --wait
    ready install-canary d-ready
    evidence d-install-canary install-canary
    chat install-canary d-chat
    record D installation pass 'Pinned standard installation completed; explicitly registered, deployed, Ready and authenticated canary answered'
    if [ "${WITH_HARNESS:-0}" = 1 ] && ! cd_d_harnesses; then
        record D harness-pi fail 'Harness prerequisites failed; check d-harness-* artifacts; no successful live check claimed'
        record D harness-omp fail 'Harness prerequisites failed; independent uninstall rows continue'
    fi
    cd_d_negative d-uninstall-in-use installation_in_use 20 cli engine uninstall "$operation" --format json
    cd_capture d-stop cli stop deployment install-canary
    ready install-canary d-stopped stopped
    cd_capture d-delete cli delete deployment install-canary --stop
    cd_capture d-remove cli engine remove "$name"
    if ! cd_d_cancel "$spec"; then
        record D cancel-mid-install fail 'Cancellation experiment failed; independent uninstall rows continue'
    fi
    if ! cd_capture d-uninstall-preview cli engine uninstall "$operation" --format json; then
        record D uninstall fail 'Fresh preview refused; inspect d-uninstall-preview.out'
        return 1
    fi
    cd_capture d-uninstall-summary /usr/bin/python3 "$HERE/d.py" "$EVIDENCE/d-uninstall-preview.out"
    digest=$(cd_json "$EVIDENCE/d-uninstall-preview.out" digest)
    printf 'session-owned consent mutation\n' >"$destination/uninstall-consent-canary"
    cd_d_negative d-uninstall-stale-inventory confirmation_stale 2 cli engine uninstall "$operation" --confirm "$digest" --yes --format json
    cd_capture d-uninstall-fresh-preview cli engine uninstall "$operation" --format json
    cd_capture d-uninstall-fresh-summary /usr/bin/python3 "$HERE/d.py" "$EVIDENCE/d-uninstall-fresh-preview.out"
    digest=$(cd_json "$EVIDENCE/d-uninstall-fresh-preview.out" digest)
    record D interrupted-removal observed 'Client-only cancellation cannot interrupt the started spawn_blocking removal; no server/worker signals attempted, and interrupted/resumed removal is not qualified'
    if ! cd_capture d-uninstall-confirm cli engine uninstall "$operation" --confirm "$digest" --yes --format json; then
        record D uninstall fail 'Fresh summary-bound confirmation refused; inspect d-uninstall-confirm.out'
        return 1
    fi
    cd_capture d-uninstall-absent test ! -e "$destination"
    record D uninstall pass 'Fresh compact inventory-bound preview confirmed after deployment/profile removal; changed inventory was refused; destination absent'
)
