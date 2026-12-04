#!/usr/bin/env bash
# No host mount is changed: this entrypoint is called only through unshare.
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  set -euo pipefail
  umask 022
  [[ ${1:-} == namespace && $# == 8 ]] || exit 2
  shift
  root=$1 binary=$2 run=$3 target=$4 uid=$5 gid=$6 groups=$7
  [[ $uid =~ ^[1-9][0-9]*$ && $gid =~ ^[0-9]+$ && $groups =~ ^[0-9]+(,[0-9]+)*$ ]] || exit 2
  [[ $run == "$root/e/runs/"* && $target == /* && -f $target && -x $target ]] || exit 2
  namespace_here=$(cd "$(dirname "$0")" && pwd)
  /usr/bin/python3 "$namespace_here/e.py" namespace-info "$root" "$binary" "$run"
  # Preserve the real executable by a bind, not a copy or a renamed host file.
  mount --bind "$target" "$run/original-nvidia-smi"
  mount -o remount,bind,ro "$run/original-nvidia-smi"
  mount --bind "$run/nvidia-smi" "$target"
  /usr/bin/python3 "$namespace_here/e.py" namespace-info "$root" "$binary" "$run"
  # setsid's child is the role's session leader; --wait preserves its real exit.
  exec setpriv --reuid "$uid" --regid "$gid" --groups "$groups" \
    env -i PATH=/usr/bin:/bin PYTHONDONTWRITEBYTECODE=1 \
    setsid --fork --wait /usr/bin/python3 "$namespace_here/e.py" exec-role "$root" "$binary" "$run"
fi

stage_e() {
  manifest_namespace e-boot-policy-probes
  python3 "$HERE/e.py" run "$SESSION_ROOT" "$RELEASE_BIN"
}

cleanup_e() {
  [ ! -d "$SESSION_ROOT/e" ] || python3 "$HERE/e.py" cleanup "$SESSION_ROOT" "$RELEASE_BIN"
}
