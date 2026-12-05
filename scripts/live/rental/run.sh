#!/usr/bin/env bash
# Foreground workstation driver; provider restart is explicitly opt-in.
set -euo pipefail
umask 077
HERE=$(cd "$(dirname "$0")" && pwd)
TARGET='' OUT='' SSH_PORT=22 RELEASE_VERSION=0.2.1 MAX_SECONDS=13800
LOCAL_ASSETS='' SSH_KEY='' REBOOT_MODE=guest INSTANCE=''
WITH_INSTALL=0 WITH_ADOPT=0 WITH_HARNESS=0 FEATURE='' CONFIRMED=0 REBOOT_OK=0 DRY=0 PURGE=0 RESUME_STAGE=0 PROBE_ONLY=0
SESSION_MODE=full MAX_SECONDS_SET=0 RELEASE_VERSION_SET=0
usage() {
  echo 'run.sh --ssh SSH_ALIAS --out DIR --owner-confirmed [--probe-only | --only-cd | --only-d | --only-e | --only-de | --persistent-reboot] [--release-version 0.2.1] [--local-assets DIR] [--ssh-key FILE] [--reboot-mode guest|shade] [--instance UUID] [--max-seconds N] [--adopt] [--install-binary FILE] [--with-harness-checks] [--purge-only] [--resume-stage] [--dry-run]' >&2
  exit 2
}
while [ $# -gt 0 ]; do
  case $1 in
    --ssh) TARGET=${2:?}; shift 2 ;;
    --out) OUT=${2:?}; shift 2 ;;
    --ssh-port) SSH_PORT=${2:?}; shift 2 ;;
    --release-version) RELEASE_VERSION=${2#v}; RELEASE_VERSION_SET=1; shift 2 ;;
    --local-assets) LOCAL_ASSETS=${2:?}; shift 2 ;;
    --ssh-key) SSH_KEY=${2:?}; shift 2 ;;
    --reboot-mode) REBOOT_MODE=${2:?}; shift 2 ;;
    --instance) INSTANCE=${2:?}; shift 2 ;;
    --max-seconds) MAX_SECONDS=${2:?}; MAX_SECONDS_SET=1; shift 2 ;;
    --owner-confirmed) CONFIRMED=1; shift ;;
    --persistent-reboot) REBOOT_OK=1; shift ;;
    --adopt) WITH_ADOPT=1; shift ;;
    --install-binary) FEATURE=${2:?}; WITH_INSTALL=1; shift 2 ;;
    --with-harness-checks) WITH_HARNESS=1; shift ;;
    --purge-only) PURGE=1; shift ;;
    --resume-stage) RESUME_STAGE=1; shift ;;
    --probe-only) PROBE_ONLY=1; shift ;;
    --only-cd) [ "$SESSION_MODE" = full ] || usage; SESSION_MODE=continuation-cd; shift ;;
    --only-d) [ "$SESSION_MODE" = full ] || usage; SESSION_MODE=continuation-d; shift ;;
    --only-e) [ "$SESSION_MODE" = full ] || usage; SESSION_MODE=continuation-e; shift ;;
    --only-de) [ "$SESSION_MODE" = full ] || usage; SESSION_MODE=continuation-de; shift ;;
    --dry-run) DRY=1; shift ;;
    *) usage ;;
  esac
done
if [[ $SESSION_MODE = continuation-e || $SESSION_MODE = continuation-de ]]; then
  E_RELEASE=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$HERE/e-release.json")
  if [ "$RELEASE_VERSION_SET" = 0 ]; then RELEASE_VERSION=$E_RELEASE; fi
  [ "$RELEASE_VERSION" = "$E_RELEASE" ] && [ -n "$LOCAL_ASSETS" ] || {
    echo 'E requires its pinned release and --local-assets; no feature build is used for E' >&2; exit 2;
  }
  [ "$SESSION_MODE" != continuation-e ] || [ "$WITH_INSTALL" = 0 ] || usage
  [ "$SESSION_MODE" != continuation-de ] || [ "$WITH_INSTALL" = 1 ] || {
    echo '--only-de requires --install-binary; use --only-e while D is not ready' >&2; exit 2;
  }
fi
[[ $RELEASE_VERSION =~ ^0\.2\.[0-9]+$ ]] || usage
[[ $MAX_SECONDS =~ ^[1-9][0-9]*$ && $SSH_PORT =~ ^[1-9][0-9]*$ ]] || usage
[ "$MAX_SECONDS" -le 13800 ] || { echo 'Maximum driver duration is 13800 seconds' >&2; exit 2; }
# Longest a live stage may change nothing under the private root. Setup gets
# double: installs and downloads there are quieter than stage evidence.
STALL_SECONDS=${RENTAL_STALL_SECONDS:-300}
[[ $STALL_SECONDS =~ ^[1-9][0-9]*$ ]] && [ "$STALL_SECONDS" -le 600 ] || { echo 'RENTAL_STALL_SECONDS must be 1-600' >&2; exit 2; }
if [ "$SESSION_MODE" != full ]; then
  [ "$WITH_ADOPT" = 0 ] || usage
  if [ "$MAX_SECONDS_SET" = 0 ]; then
    case $SESSION_MODE in
      continuation-d) MAX_SECONDS=5400 ;;
      continuation-e) MAX_SECONDS=1800 ;;
      continuation-de) MAX_SECONDS=4800 ;;
      *) MAX_SECONDS=8400 ;;
    esac
  fi
  [ "$MAX_SECONDS" -le 8400 ] || { echo 'C/D continuation is bounded to 8400 seconds, plus supervised cleanup' >&2; exit 2; }
fi
if [ "$SESSION_MODE" = continuation-d ]; then
  [ "$WITH_INSTALL" = 1 ] || { echo '--only-d requires --install-binary' >&2; exit 2; }
  [ "$MAX_SECONDS" -le 5400 ] || { echo 'D-only continuation is bounded to 5400 seconds, plus supervised cleanup' >&2; exit 2; }
fi
[ "$WITH_HARNESS" = 0 ] || [ "$WITH_INSTALL" = 1 ] || { echo 'Harness checks require --install-binary' >&2; exit 2; }
if [[ $SESSION_MODE = continuation-e || $SESSION_MODE = continuation-de ]]; then
  [ "$MAX_SECONDS" -le 4800 ] || { echo 'E and E/D are bounded to 4800 seconds, reserving cleanup within a 90-minute deadline' >&2; exit 2; }
fi
VERSIONS=(0.1.12 0.2.0 "$RELEASE_VERSION")
if [[ $SESSION_MODE = continuation-cd || $SESSION_MODE = continuation-e || $SESSION_MODE = continuation-de ]]; then VERSIONS=("$RELEASE_VERSION"); fi
if [ "$SESSION_MODE" = continuation-d ]; then VERSIONS=(); fi
[[ $REBOOT_MODE = guest || $REBOOT_MODE = shade ]] || usage
if [ "$REBOOT_MODE" = shade ]; then
  [[ $INSTANCE =~ ^[a-fA-F0-9]{8}-[a-fA-F0-9]{4}-[a-fA-F0-9]{4}-[a-fA-F0-9]{4}-[a-fA-F0-9]{12}$ ]] || usage
fi
[ -z "$SSH_KEY" ] || [ -f "$SSH_KEY" ] || usage
verify_release() {
  local dir=$1 version=$2
  python3 "$HERE/session.py" assets-check "$dir" "$version" >/dev/null
}
[ "$PROBE_ONLY" != 1 ] || [ "$PURGE" != 1 ] || usage
if [ "$PROBE_ONLY" = 0 ]; then
if [ -n "$LOCAL_ASSETS" ]; then verify_release "$LOCAL_ASSETS" "$RELEASE_VERSION"; fi
if [ -n "$OUT" ]; then
  for version in "${VERSIONS[@]}"; do
    if [ -d "$OUT/assets/$version" ]; then verify_release "$OUT/assets/$version" "$version"; fi
  done
  uv='uv-x86_64-unknown-linux-gnu.tar.gz'
  if [ -f "$OUT/assets/$uv" ] || [ -f "$OUT/assets/$uv.sha256" ]; then
    (cd "$OUT/assets"; sha256sum --status -c "$uv.sha256")
  fi
fi
fi
if [ "$DRY" = 1 ]; then
  if [ "$PROBE_ONLY" = 1 ]; then
    echo 'No connection: run the complete read-only image preflight; install, upload and launch nothing.'
    exit
  fi
  if [[ $SESSION_MODE = continuation-e || $SESSION_MODE = continuation-de ]]; then
    echo "Separate session and machine: checksum-verified local release $RELEASE_VERSION installer -> E1–E6 default standalone boot-policy observations -> optional D=$WITH_INSTALL -> collect -> cleanup."
    echo 'E-only downloads no UV, toolkit, model or engine environment; no A/B/C replay or reboot; D has an independent feature pin.'
    exit
  fi
  if [ "$SESSION_MODE" = continuation-d ]; then
    echo 'Separate session and machine: setup installer tools, toolkit and model -> D -> collect -> cleanup; no C engine environments, A/B replay or reboot.'
    exit
  fi
  if [ "$SESSION_MODE" = continuation-cd ]; then
    printf 'Separate session and machine: setup -> C four arms -> installer D=%s -> collect -> cleanup; no A/B replay or reboot.\n' "$WITH_INSTALL"
    exit
  fi
  printf '%s\n' 'No connection: prepare published release archives and optional feature binary on this workstation.' \
    "setup -> A old Ready/stop -> reboot -> old plain start twice -> reapply Ready -> stopped-state backup -> $RELEASE_VERSION Ready/stop -> reboot -> first plain start Ready" \
    "optional adopted wake=$WITH_ADOPT -> B release=$RELEASE_VERSION smoke and preflight -> C four isolated-network arms -> optional installer=$WITH_INSTALL -> collect -> cleanup proof" \
    'Reboots require persisted stage evidence, unchanged disk/state/hostname, and no remaining GPU process.'
  exit
fi
if [ "$CONFIRMED" != 1 ] || { [ "$PROBE_ONLY" = 0 ] && [ "$SESSION_MODE" = full ] && [ "$REBOOT_OK" != 1 ]; }; then
  echo 'Owner authorization is required; a live session also requires --persistent-reboot' >&2
  exit 2
fi
[[ $TARGET =~ ^[A-Za-z0-9_.@:-]+$ && $TARGET != -* ]] || usage
[ -n "$OUT" ] || usage
mkdir -p "$OUT/assets" "$OUT/results"
OUT=$(cd "$OUT" && pwd)
if [ -f "$OUT/session-mode" ]; then
  [ "$(<"$OUT/session-mode")" = "$SESSION_MODE" ] || { echo 'Session mode differs: use a fresh output directory for a separate C/D continuation' >&2; exit 2; }
elif [ "$SESSION_MODE" != full ] && [ -e "$OUT/session-id" ]; then
  echo 'Use a fresh output directory: C/D continuation is a separate session, not a resume of A/B' >&2
  exit 2
else
  printf '%s\n' "$SESSION_MODE" >"$OUT/session-mode"
fi
if [ ! -f "$OUT/session-id" ]; then python3 -c 'import uuid; print(uuid.uuid4().hex[:12])' >"$OUT/session-id"; fi
ID=$(<"$OUT/session-id")
[[ $ID =~ ^[a-f0-9]{12}$ ]] || usage
REMOTE=cr-$ID
# A new machine's host key is accepted once and pinned in the session's own
# file, so a different machine answering after a reboot is refused.
SSH_OPTS=(-p "$SSH_PORT" -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=2
  -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile="$OUT/known_hosts")
if [ -n "$SSH_KEY" ]; then SSH_OPTS+=(-i "$SSH_KEY"); fi
SSH=(ssh "${SSH_OPTS[@]}" "$TARGET")
printf -v RSYNC_SSH '%q ' ssh "${SSH_OPTS[@]}"
# Do not print destinations, user's paths or transport diagnostics verbatim.
export RENTAL_REDACT_HOME=$HOME RENTAL_REDACT_TARGET=$TARGET
exec > >(trap '' INT TERM HUP; python3 -u "$HERE/session.py" redact /unused) 2>&1
remote() { timeout --kill-after=2 "${REMOTE_TIMEOUT:-30}" "${SSH[@]}" "bash \"\$HOME/$REMOTE/live/remote.sh\" $*"; }
collect() {
  remote export || return
  timeout --kill-after=2 45 rsync -qrlt --timeout=25 -e "$RSYNC_SSH" "$TARGET:$REMOTE/export/" "$OUT/results/" || return
  if [ "$WITH_HARNESS" = 1 ]; then
    local rows
    rows=$(python3 - "$OUT/results/ledger.jsonl" <<'PY'
import json, pathlib, sys
path = pathlib.Path(sys.argv[1])
rows = path.read_text().splitlines() if path.exists() else []
for row in rows:
    json.loads(row)
print(len(rows))
PY
    ) || return
    timeout 30 "${SSH[@]}" "umask 077; printf '%s\n' '$rows' > \"\$HOME/$REMOTE/exported-rows.partial\"; mv \"\$HOME/$REMOTE/exported-rows.partial\" \"\$HOME/$REMOTE/exported-rows\"" || return
    printf '%s rows=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$rows" >>"$OUT/row-exports.log"
  fi
}
ROOT_OWNED=0 INITIALIZED=0
# shellcheck disable=SC2329 # Called by the EXIT trap handler.
cleanup_work() {
  if [ "$INITIALIZED" = 1 ]; then
    # 20+2 quiesce, 15+2 export, 25+2 copy, 25+2 purge: <=93 seconds.
    timeout --kill-after=2 20 "${SSH[@]}" "bash \"\$HOME/$REMOTE/live/remote.sh\" quiesce" || return 1
    timeout --kill-after=2 15 "${SSH[@]}" "bash \"\$HOME/$REMOTE/live/remote.sh\" export" || return 1
    timeout --kill-after=2 25 rsync -qrlt --timeout=20 -e "$RSYNC_SSH" "$TARGET:$REMOTE/export/" "$OUT/results/" || {
      echo 'Final evidence copy failed: remote root retained'; return 1;
    }
    timeout --kill-after=2 25 "${SSH[@]}" "bash \"\$HOME/$REMOTE/live/remote.sh\" purge" >"$OUT/cleanup.txt" || return 1
    grep -q CLEANUP_OK "$OUT/cleanup.txt"
  elif [ "$ROOT_OWNED" = 1 ]; then
    # No init/launch has occurred, so there is no detached worker to drain.
    timeout --kill-after=2 15 "${SSH[@]}" "rm -rf -- \"\$HOME/$REMOTE\""
  fi
}
# shellcheck disable=SC2329 # Invoked by trap.
finish() {
  local result=$?
  unset GH_TOKEN
  trap '' TERM INT
  trap - EXIT
  if ! cleanup_work; then
    echo 'Cleanup incomplete; retain evidence and stop billing at the cap' >&2
    result=1
  fi
  exit "$result"
}
trap finish EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
if [ "$PURGE" = 1 ]; then INITIALIZED=1; exit; fi
if [ "$PROBE_ONLY" = 0 ]; then
# Download only published assets; a selected local release never reaches gh.
# Credentials stay on the workstation and are never written to evidence.
GH_TOKEN="$(printf 'protocol=https\nhost=github.com\n\n' | git credential fill 2>/dev/null | sed -n 's/^password=//p')" || true
export GH_TOKEN
for version in "${VERSIONS[@]}"; do
  dir=$OUT/assets/$version
  name=capyctl-$version-linux-x86_64.tar.gz
  mkdir -p "$dir"
  if [ "$version" = "$RELEASE_VERSION" ] && [ -n "$LOCAL_ASSETS" ]; then
    for file in install.sh SHA256SUMS "$name"; do
      if [ ! "$LOCAL_ASSETS/$file" -ef "$dir/$file" ]; then cp "$LOCAL_ASSETS/$file" "$dir/$file"; fi
    done
    if [ -f "$LOCAL_ASSETS/$name.sha256" ] && [ ! "$LOCAL_ASSETS/$name.sha256" -ef "$dir/$name.sha256" ]; then
      cp "$LOCAL_ASSETS/$name.sha256" "$dir/$name.sha256"
    fi
  elif [ ! -f "$dir/install.sh" ] || [ ! -f "$dir/SHA256SUMS" ] || [ ! -f "$dir/$name" ]; then
    gh release download "v$version" --repo edurdias/capyctl --dir "$dir" --clobber \
      --pattern install.sh --pattern SHA256SUMS --pattern "$name"
  fi
  verify_release "$dir" "$version"
done
if [ "$SESSION_MODE" != continuation-e ]; then
  UV_ARCHIVE='uv-x86_64-unknown-linux-gnu.tar.gz'
  if [ ! -f "$OUT/assets/$UV_ARCHIVE" ] || [ ! -f "$OUT/assets/$UV_ARCHIVE.sha256" ]; then
    gh release download 0.12.0 --repo astral-sh/uv --dir "$OUT/assets" --clobber --pattern "$UV_ARCHIVE" --pattern "$UV_ARCHIVE.sha256"
  fi
  (cd "$OUT/assets"; sha256sum --status -c "$UV_ARCHIVE.sha256")
fi
unset GH_TOKEN
if [ "$WITH_INSTALL" = 1 ]; then
  [ -x "$FEATURE" ] && [ -f "$(dirname "$FEATURE")/source-commit" ] || { echo 'Feature binary and sibling source-commit required; see PLAN.md'; exit 1; }
  FEATURE_COMMIT=$(<"$HERE/feature-source-commit")
  grep -qx "$FEATURE_COMMIT" "$(dirname "$FEATURE")/source-commit" || { echo 'Feature commit differs from prepared description'; exit 1; }
  # Run before any SSH action. This repeats the private local protocol audit;
  # PLAN.md also requires it before creating a billable machine.
  python3 "$HERE/install_audit.py" --binary "$FEATURE" --audit-memory 512MiB --out "$OUT/installer-local-audit.json" || {
    echo 'Local installer protocol audit failed; no remote work will be launched' >&2; exit 1;
  }
  if [ "$WITH_HARNESS" = 1 ]; then
    local_node=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["node"]["archive"])' "$HERE/harness-runtime.json")
    for asset in harness-check.py "$local_node"; do
      [ -f "$(dirname "$FEATURE")/$asset" ] || { echo 'Pinned harness check and private Node asset required before SSH' >&2; exit 1; }
      cp "$(dirname "$FEATURE")/$asset" "$OUT/assets/$asset"
    done
    (cd "$(dirname "$FEATURE")"; sha256sum --check --status capyctl.sha256)
  fi
fi
fi
# Refuse a busy or unsuitable machine before installing anything. No package changes.
# Run before even the resume probe: published binaries need Ubuntu 24.04's libc.
# A provider reports a machine active before its SSH server answers: wait up to
# ten minutes for a connection, and tell a failed connection (status 255) from
# an old libc (status 3) instead of reporting both as the latter.
GLIBC_STATUS=255
GLIBC_DEADLINE=$((SECONDS + 600))
for ((attempt = 0; attempt < 60; attempt++)); do
  connection_left=$((GLIBC_DEADLINE - SECONDS))
  [ "$connection_left" -gt 0 ] || break
  connection_timeout=$((connection_left < 20 ? connection_left : 20))
  GLIBC_STATUS=0
  # shellcheck disable=SC2016
  GLIBC_VALUE=$(timeout --kill-after=2 "$connection_timeout" "${SSH[@]}" 'python3 -c '\''import os, re, sys; value = os.confstr("CS_GNU_LIBC_VERSION") or ""; print(value); match = re.fullmatch(r"glibc ([0-9]+)\.([0-9]+)", value); sys.exit(0 if match and tuple(map(int, match.groups())) >= (2, 39) else 3)'\''' 2>/dev/null) || GLIBC_STATUS=$?
  if [ "$GLIBC_STATUS" = 0 ] || [ "$GLIBC_STATUS" = 3 ]; then break; fi
  connection_left=$((GLIBC_DEADLINE - SECONDS))
  [ "$connection_left" -gt 0 ] || break
  sleep "$((connection_left < 10 ? connection_left : 10))"
done
if [ "$GLIBC_STATUS" = 3 ]; then
  echo "glibc 2.39 or newer required by selected CapyCTL binaries (found: ${GLIBC_VALUE:-unknown}); choose Ubuntu24.04; no system change attempted" >&2
  exit 1
elif [ "$GLIBC_STATUS" != 0 ]; then
  echo "No SSH connection to the machine within ten minutes (last status $GLIBC_STATUS); nothing was changed on it" >&2
  exit 1
fi
EXISTING=0
if timeout 20 "${SSH[@]}" "test -f \"\$HOME/$REMOTE/session.json\""; then EXISTING=1; fi
image_preflight() {
  # Send code on stdin: no uploaded file, environment or package is installed.
  # shellcheck disable=SC2016
  timeout --kill-after=2 90 "${SSH[@]}" "python3 - preflight \"\$HOME/$REMOTE\"" \
    <"$HERE/probe.py" >"$OUT/image-preflight.json"
  cat "$OUT/image-preflight.json"
}
if [ "$PROBE_ONLY" = 1 ]; then
  image_preflight
  echo 'Image preflight complete; no software installed or session started.'
  exit
fi
if [ "$EXISTING" = 0 ]; then image_preflight; fi
# Record ownership before mkdir: a disconnected mkdir can still have created it.
if [ "$EXISTING" = 0 ]; then ROOT_OWNED=1; fi
timeout --kill-after=2 30 "${SSH[@]}" "umask 077; mkdir -m 700 -p \"\$HOME/$REMOTE/live\" \"\$HOME/$REMOTE/assets\""
# A stable settings file is part of resume identity; never silently switch versions/options.
HARNESS=(remote.sh session.py probe.py reboot.py ab.sh cd.sh d.py harness-runtime.json e.sh e.py e-release.json install-description.json feature-source-commit)
HARNESS_SHA=$(cd "$HERE" && sha256sum run.sh install_audit.py "${HARNESS[@]}" | sha256sum | cut -d' ' -f1)
ASSETS_SHA=$(cd "$OUT/assets" && find . -type f -print0 | sort -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)
INSTANCE_SHA=$(printf %s "$INSTANCE" | sha256sum | cut -d' ' -f1)
TRANSPORT_SHA=$(printf '%s\n' "$TARGET" "$SSH_PORT" "$SSH_KEY" | sha256sum | cut -d' ' -f1)
printf 'RELEASE_VERSION=%q\nUPGRADE_VERSION=%q\nWITH_INSTALL=%q\nWITH_ADOPT=%q\nMAX_SECONDS=%q\nHARNESS_SHA=%q\nASSETS_SHA=%q\nREBOOT_MODE=%q\nINSTANCE_SHA=%q\n' "$RELEASE_VERSION" "$RELEASE_VERSION" "$WITH_INSTALL" "$WITH_ADOPT" "$MAX_SECONDS" "$HARNESS_SHA" "$ASSETS_SHA" "$REBOOT_MODE" "$INSTANCE_SHA" >"$OUT/settings.env"
printf 'TRANSPORT_SHA=%q\nSESSION_MODE=%q\nWITH_HARNESS=%q\nREQUIRE_ROW_EXPORT_ACK=%q\n' "$TRANSPORT_SHA" "$SESSION_MODE" "$WITH_HARNESS" "$WITH_HARNESS" >>"$OUT/settings.env"
timeout 30 rsync -qz --timeout=20 -e "$RSYNC_SSH" "$OUT/settings.env" "$TARGET:$REMOTE/settings.candidate"
timeout 30 "${SSH[@]}" "set -eu; cd \"\$HOME/$REMOTE\"; if test -f settings.env; then cmp settings.env settings.candidate; else mv settings.candidate settings.env; fi"
timeout 30 rsync -qrlt --timeout=20 -e "$RSYNC_SSH" "${HARNESS[@]/#/$HERE/}" "$TARGET:$REMOTE/live/"
timeout 60 rsync -qrlt --timeout=30 -e "$RSYNC_SSH" "$OUT/assets/" "$TARGET:$REMOTE/assets/"
if [ "$WITH_INSTALL" = 1 ]; then
  "${SSH[@]}" "mkdir -m 700 -p \"\$HOME/$REMOTE/bin/install-feature\""
  timeout 60 rsync -qz --timeout=30 -e "$RSYNC_SSH" "$FEATURE" "$TARGET:$REMOTE/bin/install-feature/capyctl"
  timeout 30 rsync -qz --timeout=20 -e "$RSYNC_SSH" "$(dirname "$FEATURE")/source-commit" "$TARGET:$REMOTE/bin/install-feature/"
fi
remote init
INITIALIZED=1
if [ "$SESSION_MODE" = continuation-cd ]; then
  echo 'Separate C/D continuation session; no prior A/B result is rerun or claimed.'
elif [ "$SESSION_MODE" = continuation-d ]; then
  echo 'Separate D-only continuation session; no prior A/B/C result is imported or claimed.'
elif [[ $SESSION_MODE = continuation-e || $SESSION_MODE = continuation-de ]]; then
  echo 'Separate E continuation session; no prior A/B/C/D evidence is imported or claimed; optional D uses its own pinned binary.'
fi
start=$SECONDS
while [ $((SECONDS - start)) -lt "$MAX_SECONDS" ]; do
  action=$(remote next) || exit 1
  case $action in
    done) printf 'Session complete; collecting evidence and cleaning up.\n'; exit ;;
    reboot)
      armed=$(remote arm)
      collect
      # An SSH disconnect after the accepted reboot is expected. No blind reboot retry.
      if [ "$armed" = new ]; then
        if [ "$REBOOT_MODE" = shade ]; then
          if ! shade instances restart "$INSTANCE" --agent-mode=false --no-interactive --output-format json --timeout 30s >/dev/null 2>&1; then
            echo 'Provider restart request failed (details withheld)' >&2; exit 1
          fi
          echo 'Provider restart request accepted'
        else remote reboot || true
        fi
      fi
      connected=0
      for ((waited=0; waited<600; waited+=10)); do
        sleep 10
        if remote resume; then connected=1; break; fi
      done
      [ "$connected" = 1 ] || { echo 'Reboot did not return at the configured SSH target with unchanged disk/state/hostname and a new boot ID; address may have changed. Stop rental.'; exit 1; }
      ;;
    *)
      if [ "$RESUME_STAGE" = 1 ]; then remote retry "$action"; RESUME_STAGE=0; fi
      remote launch "$action" >/dev/null
      stall_limit=$STALL_SECONDS
      if [ "$action" = setup ]; then stall_limit=$((STALL_SECONDS * 2)); fi
      disconnected=-1
      while :; do
        remaining=$((MAX_SECONDS - (SECONDS - start)))
        [ "$remaining" -gt 0 ] || { echo 'Session deadline: stop further work and billing'; exit 1; }
        if [ "$disconnected" -ge 0 ]; then
          transport_left=$((300 - (SECONDS - disconnected)))
          [ "$transport_left" -gt 0 ] || { echo 'SSH transport unavailable for five minutes; evidence retained locally'; exit 1; }
          if [ "$remaining" -gt "$transport_left" ]; then remaining=$transport_left; fi
        fi
        poll_timeout=$((remaining < 30 ? remaining : 30))
        status_started=$SECONDS
        if status=$(REMOTE_TIMEOUT="$poll_timeout" remote status "$action"); then disconnected=-1; else
          status_rc=$?
          case $status_rc in
            255|124|137) ;;
            *) echo "Remote status failed (exit $status_rc), not an SSH transport failure; collecting evidence and stopping" >&2
               collect || true
               exit 1 ;;
          esac
          if [ "$disconnected" -lt 0 ]; then disconnected=$status_started; fi
          transport_left=$((300 - (SECONDS - disconnected)))
          [ "$transport_left" -gt 0 ] || { echo 'SSH transport unavailable for five minutes; evidence retained locally'; exit 1; }
          sleep "$((transport_left < 15 ? transport_left : 15))"
          continue
        fi
        collect || true
        if [ "$status" != running ]; then break; fi
        [ $((SECONDS - start)) -lt "$MAX_SECONDS" ] || { echo 'Session deadline: stop further work and billing'; exit 1; }
        # A stage that is alive but changes nothing is a hang, not a long run.
        # An unanswered idle probe is a transport matter for the next status poll.
        if idle=$(REMOTE_TIMEOUT=20 remote idle) && [[ $idle =~ ^[0-9]+$ ]] && [ "$idle" -gt "$stall_limit" ]; then
          printf 'Stage %s made no progress for %ss (limit %ss); recording its process tree, collecting evidence and stopping\n' "$action" "$idle" "$stall_limit"
          remote stall "$action" "$idle" "$stall_limit" || true
          collect || true
          exit 1
        fi
        sleep "$((WITH_HARNESS == 1 ? 3 : 15))"
      done
      if [ "$status" != 0 ]; then
        if [ "$status" = 125 ]; then
          printf 'Stage %s failed: worker exited without completion (status 125); collected evidence, refusing later stages\n' "$action"
        else
          printf 'Stage %s failed: worker exit status %s; collected evidence, refusing later stages\n' "$action" "$status"
        fi
        exit 1
      fi
      remote complete "$action"
      ;;
  esac
done
echo 'Session deadline reached; owner must stop the rental now' >&2
exit 1
