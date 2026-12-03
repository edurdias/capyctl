#!/usr/bin/env bash
# Foreground workstation driver. No provider API, lab configuration or remote build.
set -euo pipefail
umask 077
HERE=$(cd "$(dirname "$0")" && pwd)
TARGET='' OUT='' SSH_PORT=22 RELEASE_VERSION=0.2.0 MAX_SECONDS=14400
WITH_INSTALL=0 WITH_ADOPT=0 FEATURE='' CONFIRMED=0 REBOOT_OK=0 DRY=0 PURGE=0 RESUME_STAGE=0
usage() {
  echo 'run.sh --ssh SSH_ALIAS --out DIR --owner-confirmed --persistent-reboot [--release-version 0.2.1] [--adopt] [--install-binary FILE] [--purge-only] [--resume-stage] [--dry-run]' >&2
  exit 2
}
while [ $# -gt 0 ]; do
  case $1 in
    --ssh) TARGET=${2:?}; shift 2 ;;
    --out) OUT=${2:?}; shift 2 ;;
    --ssh-port) SSH_PORT=${2:?}; shift 2 ;;
    --release-version) RELEASE_VERSION=${2#v}; shift 2 ;;
    --max-seconds) MAX_SECONDS=${2:?}; shift 2 ;;
    --owner-confirmed) CONFIRMED=1; shift ;;
    --persistent-reboot) REBOOT_OK=1; shift ;;
    --adopt) WITH_ADOPT=1; shift ;;
    --install-binary) FEATURE=${2:?}; WITH_INSTALL=1; shift 2 ;;
    --purge-only) PURGE=1; shift ;;
    --resume-stage) RESUME_STAGE=1; shift ;;
    --dry-run) DRY=1; shift ;;
    *) usage ;;
  esac
done
[[ $RELEASE_VERSION =~ ^0\.2\.[0-9]+$ ]] || usage
[[ $MAX_SECONDS =~ ^[1-9][0-9]*$ && $SSH_PORT =~ ^[1-9][0-9]*$ ]] || usage
[ "$MAX_SECONDS" -le 18000 ] || { echo 'Maximum session is five hours including optional stages' >&2; exit 2; }
if [ "$DRY" = 1 ]; then
  printf '%s\n' 'No connection: prepare published release archives and optional feature binary on this workstation.' \
    'setup -> A old Ready/stop -> reboot -> old plain start twice -> reapply Ready -> stopped-state backup -> 0.2.0 Ready/stop -> reboot -> first plain start Ready' \
    "optional adopted wake=$WITH_ADOPT -> B release=$RELEASE_VERSION smoke and preflight -> C four isolated-network arms -> optional installer=$WITH_INSTALL -> collect -> cleanup proof" \
    'Reboots require persisted stage evidence, unchanged disk/state/hostname, and no remaining GPU process.'
  exit
fi
[ "$CONFIRMED" = 1 ] && [ "$REBOOT_OK" = 1 ] || { echo 'Confirm AGENTS paragraph and provider persistent guest-reboot support first' >&2; exit 2; }
[[ $TARGET =~ ^[A-Za-z0-9_.@:-]+$ && $TARGET != -* ]] || usage
[ -n "$OUT" ] || usage
mkdir -p "$OUT/assets" "$OUT/results"
OUT=$(cd "$OUT" && pwd)
if [ ! -f "$OUT/session-id" ]; then python3 -c 'import uuid; print(uuid.uuid4().hex[:12])' >"$OUT/session-id"; fi
ID=$(<"$OUT/session-id")
[[ $ID =~ ^[a-f0-9]{12}$ ]] || usage
REMOTE=cr-$ID
SSH_OPTS=(-p "$SSH_PORT" -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=2)
SSH=(ssh "${SSH_OPTS[@]}" "$TARGET")
RSYNC_SSH="ssh ${SSH_OPTS[*]}"
# Do not print destinations, user's paths or transport diagnostics verbatim.
export RENTAL_REDACT_HOME=$HOME RENTAL_REDACT_TARGET=$TARGET
exec > >(python3 -u "$HERE/session.py" redact /unused) 2>&1
remote() { timeout --kill-after=2 30 "${SSH[@]}" "bash \"\$HOME/$REMOTE/live/remote.sh\" $*"; }
collect() {
  remote export && timeout --kill-after=2 45 rsync -qrlt --timeout=25 -e "$RSYNC_SSH" "$TARGET:$REMOTE/export/" "$OUT/results/"
}
cleanup() {
  collect || { echo 'Final evidence copy failed: remote root retained; owner must stop billing at the cap'; return 1; }
  remote purge | tee "$OUT/cleanup.txt"
  grep -q CLEANUP_OK "$OUT/cleanup.txt"
}
if [ "$PURGE" = 1 ]; then cleanup; exit; fi
# Authenticated download is local only. Never copy a token or credentials to the rental.
GH_TOKEN="$(printf 'protocol=https\nhost=github.com\n\n' | git credential fill 2>/dev/null | sed -n 's/^password=//p')"
export GH_TOKEN
for version in 0.1.12 0.2.0 "$RELEASE_VERSION"; do
  name=capyctl-$version-linux-x86_64.tar.gz
  if [ ! -f "$OUT/assets/$name" ]; then
    gh release download "v$version" --repo edurdias/capyctl --dir "$OUT/assets" --pattern "$name" --pattern "$name.sha256"
  fi
  (cd "$OUT/assets"; sha256sum -c "$name.sha256")
done
UV_ARCHIVE=uv-x86_64-unknown-linux-gnu.tar.gz
if [ ! -f "$OUT/assets/$UV_ARCHIVE" ]; then
  gh release download 0.12.0 --repo astral-sh/uv --dir "$OUT/assets" --pattern "$UV_ARCHIVE" --pattern "$UV_ARCHIVE.sha256"
fi
(cd "$OUT/assets"; sha256sum -c "$UV_ARCHIVE.sha256")
unset GH_TOKEN
if [ "$WITH_INSTALL" = 1 ]; then
  [ -x "$FEATURE" ] && [ -f "$(dirname "$FEATURE")/source-commit" ] || { echo 'Feature binary and sibling source-commit required; see PLAN.md'; exit 1; }
  grep -qx b29a0f402d09b851c0d0f6d7a2f23ceacfefbf46 "$(dirname "$FEATURE")/source-commit" || { echo 'Feature commit differs from prepared description'; exit 1; }
fi
# Refuse a busy or unsuitable machine before installing anything. No package changes.
EXISTING=0
if timeout 20 "${SSH[@]}" "test -f \"\$HOME/$REMOTE/session.json\""; then EXISTING=1; fi
if [ "$EXISTING" = 0 ]; then
# shellcheck disable=SC2016
timeout --kill-after=2 30 "${SSH[@]}" 'set -eu; test "$(uname -m)" = x86_64; for c in bash python3 curl tar gzip xz sha256sum findmnt nvidia-smi timeout setsid rsync git cc c++ make strace unshare ip jq; do command -v "$c" >/dev/null; done; sudo -n true; test -z "$(nvidia-smi --query-compute-apps=pid --format=csv,noheader)"; python3 -c '\''import shutil; assert shutil.disk_usage(".").free >= 120*1024**3, "120 GiB free required"'\''; nvidia-smi --query-gpu=memory.total --format=csv,noheader,nounits | awk '\''NR==1 {if ($1<24000) exit 1} END {if (NR!=1) exit 1}'\'''
fi
"${SSH[@]}" "umask 077; mkdir -m 700 -p \"\$HOME/$REMOTE/live\" \"\$HOME/$REMOTE/assets\""
# A stable settings file is part of resume identity; never silently switch versions/options.
HARNESS=(remote.sh session.py probe.py ab.sh cd.sh install-description.json)
HARNESS_SHA=$(cd "$HERE" && sha256sum run.sh "${HARNESS[@]}" | sha256sum | cut -d' ' -f1)
printf 'RELEASE_VERSION=%q\nWITH_INSTALL=%q\nWITH_ADOPT=%q\nMAX_SECONDS=%q\nHARNESS_SHA=%q\n' "$RELEASE_VERSION" "$WITH_INSTALL" "$WITH_ADOPT" "$MAX_SECONDS" "$HARNESS_SHA" >"$OUT/settings.env"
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
start=$SECONDS
while [ $((SECONDS - start)) -lt "$MAX_SECONDS" ]; do
  action=$(remote next) || { collect || true; exit 1; }
  case $action in
    done) cleanup; printf 'Session complete; evidence collected. Shut down/delete the rental now.\n'; exit ;;
    reboot)
      armed=$(remote arm)
      collect
      # An SSH disconnect after the accepted reboot is expected. No blind reboot retry.
      if [ "$armed" = new ]; then remote reboot || true; fi
      connected=0
      for ((waited=0; waited<600; waited+=10)); do
        sleep 10
        if remote resume; then connected=1; break; fi
      done
      [ "$connected" = 1 ] || { echo 'Reboot did not return with the same disk, state and hostname in ten minutes; stop rental'; exit 1; }
      ;;
    *)
      if [ "$RESUME_STAGE" = 1 ]; then remote retry "$action"; RESUME_STAGE=0; fi
      remote launch "$action" >/dev/null
      disconnected=0
      while :; do
        if status=$(remote status "$action"); then disconnected=0; else
          disconnected=$((disconnected + 15))
          [ "$disconnected" -lt 300 ] || { echo 'Transport lost for five minutes; evidence retained locally'; exit 1; }
          sleep 15; continue
        fi
        collect || true
        if [ "$status" != running ]; then break; fi
        [ $((SECONDS - start)) -lt "$MAX_SECONDS" ] || { echo 'Session deadline: stop further work and billing'; exit 1; }
        sleep 15
      done
      if [ "$status" != 0 ]; then
        printf 'Stage %s failed; collected evidence, refusing later stages\n' "$action"
        cleanup || true
        exit 1
      fi
      remote complete "$action"
      ;;
  esac
done
echo 'Session deadline reached; owner must stop the rental now' >&2
exit 1
