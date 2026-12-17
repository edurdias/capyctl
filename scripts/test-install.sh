#!/usr/bin/env bash
# Exercise packaging/install.sh against a local, fake GitHub release.
#
#   scripts/test-install.sh [TARBALL]
#
# With TARBALL (a packaging/release.sh output), that archive is served;
# otherwise a fake one is built whose bin/keystone is a stub that prints its
# version. Everything happens under a scratch HOME: no real systemd, no
# network, no GitHub. Each case runs under every POSIX shell found (sh, dash,
# bash --posix). Cases:
#
#   - file:// install (KEYSTONE_INSTALL_BASE_URL) of the binary and a user unit,
#     with the unit's ExecStart pointed at the installed binary, over an
#     earlier layout whose share/keystone/docs is removed;
#   - --system with PREFIX/UNIT_DIR (system unit, no --user reload);
#   - the private-repository API path (GITHUB_TOKEN, a fake curl standing in
#     for api.github.com, gh unavailable);
#   - refusals: a tarball whose checksum differs from SHA256SUMS, a tarball
#     SHA256SUMS does not list, a file inside the archive that does not match
#     the archive's own SHA256SUMS, an unknown --systemd role, an archive without
#     BUILDINFO or whose manifest omits it; each exits 1 and none of them
#     leaves a binary behind;
#   - the C library check (fake getconf and ldd on PATH, archives whose
#     BUILDINFO records glibc_required 2.34 and glibc_warns_below 2.39): an
#     older glibc, and a non-glibc one (musl), are refused before anything is
#     placed, with a message naming the found and the required version; glibc
#     between the two installs with a warning; a sufficient glibc (compared
#     numerically: 2.100 is newer than 2.39) installs silently; a distribution-
#     branded GNU ldd banner (Gentoo) is read, another ldd is not taken for
#     glibc; an unanswering getconf and ldd warn and install; an archive without the fields (0.2.1
#     and earlier) is not checked, and one whose binary does not run names the
#     C library in its refusal;
#   - no --version while only pre-releases exist: the refusal names GitHub's
#     latest-release rule and --version, with and without a token;
#   - --uninstall removes what was installed and keeps state.
set -euo pipefail

root=$(git -C "$(dirname "$0")/.." rev-parse --show-toplevel)
installer=$root/packaging/install.sh
work=$(mktemp -d "${TMPDIR:-/tmp}/keystone-test-install.XXXXXX")
trap 'rm -rf "$work"' EXIT

failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }
pass() { echo "ok:   $*"; }

arch=$(uname -m)
case $arch in amd64) arch=x86_64 ;; arm64) arch=aarch64 ;; esac

# --- the release fixture -----------------------------------------------------
# Build the fixture with release modes, independently of the runner's umask.
umask 022
release=$work/release
mkdir -p "$release"
if [ $# -ge 1 ]; then
  tarball=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
  name=$(basename "$tarball" .tar.gz)
  version=${name#keystone-}
  version=${version%-linux-*}
  cp "$tarball" "$release/"
else
  version=0.0.0-test
  name=keystone-$version-linux-$arch
  pkg=$work/build/$name
  mkdir -p "$pkg/bin"
  printf '#!/bin/sh\necho "keystone %s"\n' "$version" >"$pkg/bin/keystone"
  chmod 0755 "$pkg/bin/keystone"
  mkdir -p "$pkg/packaging"
  cp -R "$root/packaging/systemd" "$pkg/packaging/"
  cp "$root/LICENSE" "$pkg/LICENSE"
  printf 'name: keystone\nversion: %s\nglibc_required: 2.34\nglibc_warns_below: 2.39\n' "$version" >"$pkg/BUILDINFO"
  (cd "$pkg" && find . -type f -printf '%P\n' | LC_ALL=C sort | xargs -d '\n' sha256sum) >"$work/sums"
  mv "$work/sums" "$pkg/SHA256SUMS"
  tar -C "$work/build" -czf "$release/$name.tar.gz" "$name"
fi
cp "$installer" "$release/install.sh"
(cd "$release" && sha256sum "$name.tar.gz" install.sh >SHA256SUMS)

# A fake systemctl that records its arguments.
fakebin=$work/fakebin
mkdir -p "$fakebin"
cat >"$fakebin/systemctl" <<'EOF'
#!/bin/sh
echo "$*" >>"$SYSTEMCTL_LOG"
EOF
# gh is unavailable in every case: the fixture is served another way.
printf '#!/bin/sh\nexit 1\n' >"$fakebin/gh"
# The C library the machine "has": FAKE_GETCONF is getconf's GNU_LIBC_VERSION
# answer (empty: getconf fails, as on musl), FAKE_LDD the first line `ldd
# --version` prints (empty: ldd fails silently; a line naming musl goes to
# stderr with a non-zero status, as musl's ldd does).
cat >"$fakebin/getconf" <<'EOF'
#!/bin/sh
if [ "$1" = GNU_LIBC_VERSION ] && [ -n "${FAKE_GETCONF:-}" ]; then
  echo "$FAKE_GETCONF"
else
  echo "getconf: $1: unknown variable" >&2
  exit 1
fi
EOF
cat >"$fakebin/ldd" <<'EOF'
#!/bin/sh
[ -n "${FAKE_LDD:-}" ] || exit 1
case $FAKE_LDD in
  *musl*) echo "$FAKE_LDD" >&2; exit 1 ;;
  *) echo "$FAKE_LDD" ;;
esac
EOF
chmod 0755 "$fakebin/systemctl" "$fakebin/gh" "$fakebin/getconf" "$fakebin/ldd"

# A copy of the release whose BUILDINFO has its glibc_ lines replaced by the
# given ones, and optionally another bin/keystone, with the archive's own
# SHA256SUMS and the release SHA256SUMS rewritten to match:
# `variant NAME BINARY_SCRIPT [BUILDINFO_LINE ...]` (an empty script keeps the
# binary). Served from $work/variant-NAME.
variant() {
  local dir=$work/variant-$1 binary=$2 line pkgdir
  shift 2
  mkdir -p "$dir/x"
  tar -xzf "$release/$name.tar.gz" -C "$dir/x"
  pkgdir=$dir/x/$name
  chmod -R u+w "$pkgdir"
  { grep -v '^glibc_' "$pkgdir/BUILDINFO" || true; } >"$pkgdir/BUILDINFO.new"
  for line in "$@"; do printf '%s\n' "$line" >>"$pkgdir/BUILDINFO.new"; done
  mv "$pkgdir/BUILDINFO.new" "$pkgdir/BUILDINFO"
  if [ -n "$binary" ]; then
    printf '%s' "$binary" >"$pkgdir/bin/keystone"
    chmod 0755 "$pkgdir/bin/keystone"
  fi
  # VARIANT_DROP=file removes BUILDINFO from the archive and its manifest;
  # VARIANT_DROP=entry keeps the file but leaves it out of the manifest;
  # VARIANT_DROP=backup lists only a different file named "BUILDINFO backup".
  [ "${VARIANT_DROP:-}" != file ] || rm -f "$pkgdir/BUILDINFO"
  [ "${VARIANT_DROP:-}" != backup ] || cp "$pkgdir/BUILDINFO" "$pkgdir/BUILDINFO backup"
  rm -f "$pkgdir/SHA256SUMS"
  (cd "$pkgdir" && find . -type f -printf '%P\n' | LC_ALL=C sort | xargs -d '\n' sha256sum) >"$dir/sums"
  case ${VARIANT_DROP:-} in
    entry | backup) grep -v ' BUILDINFO$' "$dir/sums" >"$dir/sums.new"; mv "$dir/sums.new" "$dir/sums" ;;
  esac
  mv "$dir/sums" "$pkgdir/SHA256SUMS"
  tar -C "$dir/x" -czf "$dir/$name.tar.gz" "$name"
  (cd "$dir" && sha256sum "$name.tar.gz" >SHA256SUMS)
}
variant glibc '' 'glibc_required: 2.34' 'glibc_warns_below: 2.39'
variant glibc-same '' 'glibc_required: 2.39' 'glibc_warns_below: 2.39'
variant glibc-bad '' 'glibc_required: banana'
variant nofield ''
variant nofield-broken $'#!/bin/sh\nexit 1\n'
VARIANT_DROP='file'
variant nobuildinfo ''
VARIANT_DROP='entry'
variant unlisted-buildinfo ''
VARIANT_DROP='backup'
variant backup-buildinfo ''
VARIANT_DROP=''

shells=()
for candidate in sh dash; do
  command -v "$candidate" >/dev/null && shells+=("$candidate")
done
shells+=("bash --posix")

case_no=0
fresh_home() {
  case_no=$((case_no + 1))
  home=$work/home-$case_no
  mkdir -p "$home"
  log=$work/systemctl-$case_no.log
  : >"$log"
}

# Run the installer as a user would: `run SHELL [VAR=value ...] -- [ARG ...]`.
run() {
  local shell=$1
  local -a vars=()
  shift
  while [ $# -gt 0 ] && [ "$1" != -- ]; do vars+=("$1"); shift; done
  [ $# -gt 0 ] && shift
  # shellcheck disable=SC2086  # "bash --posix" is a command and a flag
  # A machine whose glibc is new enough, unless the case says otherwise.
  env -i HOME="$home" PATH="$fakebin:/usr/bin:/bin" TMPDIR="$work" \
    SYSTEMCTL="$fakebin/systemctl" SYSTEMCTL_LOG="$log" FAKE_GETCONF="glibc 99.0" "${vars[@]}" \
    $shell "$installer" "$@"
}

for shell in "${shells[@]}"; do
  label="[$shell]"

  # --- user install over file:// --------------------------------------------
  # Over an earlier layout that kept the guides in share/keystone/docs.
  fresh_home
  mkdir -p "$home/.local/share/keystone/docs/operations"
  echo old >"$home/.local/share/keystone/docs/operations/install.md"
  if out=$(run "$shell" KEYSTONE_INSTALL_BASE_URL="file://$release" -- --version "v$version" --systemd host 2>&1); then
    bin=$home/.local/bin/keystone
    unit=$home/.config/systemd/user/keystone-host.service
    problems=()
    [ -x "$bin" ] || problems+=("no executable $bin")
    [ "$(stat -c %a "$bin" 2>/dev/null)" = 755 ] || problems+=("binary mode is not 0755")
    [ "$("$bin" --version 2>/dev/null)" = "keystone $version" ] || problems+=("binary does not report $version")
    grep -qx "ExecStart=$bin start host --config \${KEYSTONE_CONFIG}" "$unit" 2>/dev/null ||
      problems+=("unit ExecStart does not run the installed binary")
    grep -qx "Documentation=https://github.com/shardiolabs/keystone/blob/main/docs/guide/install.md" "$unit" 2>/dev/null ||
      problems+=("unit Documentation does not point at the site")
    [ -e "$home/.local/share/keystone/docs" ] && problems+=("the old share/keystone/docs was not removed")
    printf '%s\n' "$out" | grep -qx "next: https://github.com/shardiolabs/keystone/blob/main/docs/guide/install.md" ||
      problems+=("no next: line naming the site")
    [ -f "$home/.local/share/keystone/LICENSE" ] || problems+=("license not installed")
    [ -f "$home/.local/share/keystone/packaging/systemd/system/keystone-server.service" ] || problems+=("units not kept")
    grep -qx -- '--user daemon-reload' "$log" || problems+=("no systemctl --user daemon-reload")
    grep -q 'enable\|start' "$log" && problems+=("the unit was enabled or started")
    # systemd >= 254 would otherwise link the state root to ~/.config/keystone.
    { [ -d "$home/.local/state/keystone" ] && [ ! -L "$home/.local/state/keystone" ] &&
      [ "$(stat -c %a "$home/.local/state/keystone")" = 700 ]; } ||
      problems+=("the state root ~/.local/state/keystone is not a 0700 directory")
    if [ "${#problems[@]}" -eq 0 ]; then pass "$label user install over file://"; else
      for p in "${problems[@]}"; do fail "$label user install: $p"; done; echo "$out" >&2; fi

    # SPEC §15.2 / T03: archive extraction must use the installer's fixed
    # public modes, not a restrictive or permissive caller umask.
    for mask in 077 000; do
      if (umask "$mask"; run "$shell" KEYSTONE_INSTALL_BASE_URL="file://$release" -- --version "$version" >/dev/null 2>&1) &&
        [ "$(stat -c %a "$home/.local/share/keystone/packaging")" = 755 ] &&
        [ "$(stat -c %a "$home/.local/share/keystone/packaging/systemd/user/keystone-host.service")" = 644 ]; then
        pass "$label extraction modes under umask $mask"
      else
        fail "$label extraction modes under umask $mask"
      fi
    done

    # Reinstall is idempotent; a second role's unit is added to the record.
    if run "$shell" KEYSTONE_INSTALL_BASE_URL="file://$release" -- --version "$version" --systemd standalone >/dev/null 2>&1 &&
      [ -f "$home/.config/systemd/user/keystone-standalone.service" ] && [ -f "$unit" ]; then
      pass "$label reinstall adds a unit and keeps the first"
    else
      fail "$label reinstall"
    fi

    # --- uninstall keeps state ------------------------------------------------
    mkdir -p "$home/.local/state/keystone/host"
    echo keep >"$home/.local/state/keystone/host/sentinel"
    : >"$log"
    if run "$shell" -- --uninstall >/dev/null 2>&1 && [ ! -e "$bin" ] && [ ! -e "$unit" ] &&
      [ ! -e "$home/.config/systemd/user/keystone-standalone.service" ] &&
      [ ! -e "$home/.local/share/keystone" ] && [ -f "$home/.local/state/keystone/host/sentinel" ] &&
      grep -qx -- '--user daemon-reload' "$log"; then
      pass "$label uninstall removes the install and keeps state"
    else
      fail "$label uninstall"
    fi

    # A state root systemd already replaced by its compatibility link is
    # reported, never touched.
    fresh_home
    mkdir -p "$home/.config/keystone" "$home/.local/state"
    ln -s ../../.config/keystone "$home/.local/state/keystone"
    if out=$(run "$shell" KEYSTONE_INSTALL_BASE_URL="file://$release" -- --version "$version" --systemd host 2>&1) &&
      printf '%s\n' "$out" | grep -q 'is a symlink' && [ -L "$home/.local/state/keystone" ]; then
      pass "$label warns about a linked state root and leaves it"
    else
      fail "$label linked state root"; echo "$out" >&2
    fi

  else
    fail "$label user install over file:// exited non-zero"
    echo "$out" >&2
  fi

  # --- system install under a prefix -----------------------------------------
  fresh_home
  if run "$shell" KEYSTONE_INSTALL_BASE_URL="file://$release" PREFIX="$home/usr" UNIT_DIR="$home/etc" -- \
    --system --version "$version" --systemd server >/dev/null 2>&1 &&
    grep -qx "ExecStart=$home/usr/bin/keystone start server --config \${KEYSTONE_CONFIG}" "$home/etc/keystone-server.service" &&
    grep -qx 'User=keystone' "$home/etc/keystone-server.service" &&
    grep -qx 'daemon-reload' "$log"; then
    pass "$label system install (system unit, system reload)"
  else
    fail "$label system install"
  fi

  # --- private repository through the API with a token ------------------------
  fresh_home
  api=$work/api-$case_no
  mkdir -p "$api"
  cat >"$api/release.json" <<EOF
{"url":"https://api.github.com/repos/o/r/releases/1","assets_url":"https://api.github.com/repos/o/r/releases/1/assets","tag_name":"v$version","assets":[
  {"url": "https://api.github.com/repos/o/r/releases/assets/11", "id": 11, "name": "SHA256SUMS", "uploader": {"url": "https://api.github.com/users/u"}},
  {"url": "https://api.github.com/repos/o/r/releases/assets/12", "id": 12, "name": "$name.tar.gz", "uploader": {"url": "https://api.github.com/users/u"}}]}
EOF
  cat >"$fakebin/curl" <<EOF
#!/bin/sh
# Fake curl: serves the fixture for api.github.com, requires the token.
out=; url=; auth=no
while [ \$# -gt 0 ]; do
  case \$1 in
    -o) out=\$2; shift 2 ;;
    -H) case \$2 in "Authorization: Bearer secret-token") auth=yes ;; esac; shift 2 ;;
    --proto) shift 2 ;;
    -*) shift ;;
    *) url=\$1; shift ;;
  esac
done
[ \$auth = yes ] || exit 22
case \$url in
  https://api.github.com/repos/o/r/releases/tags/v$version) cp "$api/release.json" "\$out" ;;
  https://api.github.com/repos/o/r/releases/assets/11) cp "$release/SHA256SUMS" "\$out" ;;
  https://api.github.com/repos/o/r/releases/assets/12) cp "$release/$name.tar.gz" "\$out" ;;
  *) exit 22 ;;
esac
EOF
  chmod 0755 "$fakebin/curl"
  if run "$shell" GITHUB_TOKEN=secret-token -- --repo o/r --version "$version" >/dev/null 2>&1 &&
    [ "$("$home/.local/bin/keystone" --version)" = "keystone $version" ]; then
    pass "$label private release through the API with GITHUB_TOKEN"
  else
    fail "$label private release through the API with GITHUB_TOKEN"
  fi
  fresh_home
  if run "$shell" GITHUB_TOKEN=wrong -- --repo o/r --version "$version" >/dev/null 2>&1 ||
    [ -e "$home/.local/bin/keystone" ]; then
    fail "$label a rejected token must not install"
  else
    pass "$label a rejected token installs nothing"
  fi
  # Without --version, when the repository has only pre-releases: GitHub's
  # releases/latest answers 404, and the refusal names that cause and how to
  # pass a version, not only a private-repository guess.
  printf '#!/bin/sh\nexit 22\n' >"$fakebin/curl"
  chmod 0755 "$fakebin/curl"
  for token in "" secret-token; do
    fresh_home
    if out=$(run "$shell" ${token:+GITHUB_TOKEN=$token} -- --repo o/r 2>&1); then
      fail "$label no --version with only pre-releases: installed anyway"
    elif grep -qF "skips pre-releases" <<<"$out" && grep -qF -- "--version v0.1.0" <<<"$out" &&
      { [ -n "$token" ] || grep -qF "gh auth login" <<<"$out"; } && [ ! -e "$home/.local/bin/keystone" ]; then
      pass "$label no --version with only pre-releases names the cause${token:+ (token)}"
    else
      fail "$label no --version with only pre-releases: message '$out'"
    fi
  done
  rm -f "$fakebin/curl"

  # --- refusals -----------------------------------------------------------------
  refuse() { # $1 description, $2 release dir, $3 expected message, rest: args
    local what=$1 dir=$2 message=$3 out
    shift 3
    fresh_home
    local status=0
    out=$(run "$shell" KEYSTONE_INSTALL_BASE_URL="file://$dir" -- "$@" 2>&1) || status=$?
    if [ "$status" -eq 0 ]; then
      fail "$label $what: installed anyway"
    elif [ "$status" -ne 1 ]; then
      fail "$label $what: exit status $status, not 1"
    elif [ -e "$home/.local/bin/keystone" ]; then
      fail "$label $what: left a binary behind"
    elif ! grep -qF -- "$message" <<<"$out"; then
      fail "$label $what: message '$out' lacks '$message'"
    else
      pass "$label refuses $what"
    fi
  }

  bad=$work/bad-sum
  mkdir -p "$bad"
  cp "$release/$name.tar.gz" "$bad/"
  printf '%064d  %s\n' 0 "$name.tar.gz" >"$bad/SHA256SUMS"
  refuse "a checksum mismatch" "$bad" "checksum mismatch" --version "$version"

  unlisted=$work/unlisted
  mkdir -p "$unlisted"
  cp "$release/$name.tar.gz" "$unlisted/"
  printf '%064d  %s\n' 0 other.tar.gz >"$unlisted/SHA256SUMS"
  refuse "an unlisted tarball" "$unlisted" "lists no" --version "$version"

  inner=$work/inner
  if [ ! -d "$inner" ]; then
    mkdir -p "$inner/x"
    tar -xzf "$release/$name.tar.gz" -C "$inner/x"
    chmod u+w "$inner/x/$name/packaging/systemd/user/keystone-host.service"
    echo tampered >>"$inner/x/$name/packaging/systemd/user/keystone-host.service"
    tar -C "$inner/x" -czf "$inner/$name.tar.gz" "$name"
    (cd "$inner" && sha256sum "$name.tar.gz" >SHA256SUMS)
  fi
  refuse "a file that fails the archive's SHA256SUMS" "$inner" "does not match its SHA256SUMS" --version "$version"

  refuse "an archive without BUILDINFO" "$work/variant-nobuildinfo" "does not list BUILDINFO" --version "$version"
  refuse "an archive whose manifest omits BUILDINFO" "$work/variant-unlisted-buildinfo" "does not list BUILDINFO" --version "$version"
  refuse "an archive whose manifest lists only BUILDINFO backup" "$work/variant-backup-buildinfo" "does not list BUILDINFO" --version "$version"
  refuse "an unknown role" "$release" "--systemd takes" --version "$version" --systemd router
  refuse "a missing release" "$release" "cannot download" --version 9.9.9

  # --- the C library check ------------------------------------------------------
  # `libc_case WHAT RELEASE_DIR GETCONF LDD installed|refused NEEDLE...`: install
  # (with a user unit) from RELEASE_DIR on a machine whose getconf and ldd
  # answer GETCONF and LDD; every NEEDLE must appear in the output, a NEEDLE
  # starting with ! must not, and a refusal leaves nothing behind.
  libc_case() {
    local what=$1 dir=$2 getconf=$3 ldd=$4 expect=$5 out status=0 needle
    local -a problems=()
    shift 5
    fresh_home
    out=$(run "$shell" KEYSTONE_INSTALL_BASE_URL="file://$dir" FAKE_GETCONF="$getconf" FAKE_LDD="$ldd" -- \
      --version "$version" --systemd host 2>&1) || status=$?
    case $expect in
      installed)
        { [ "$status" -eq 0 ] && [ -x "$home/.local/bin/keystone" ]; } || problems+=("did not install (status $status)") ;;
      refused)
        [ "$status" -eq 1 ] || problems+=("exit status $status, not 1")
        { [ ! -e "$home/.local/bin" ] && [ ! -e "$home/.local/share/keystone" ] && [ ! -e "$home/.config/systemd" ]; } ||
          problems+=("placed files before refusing") ;;
    esac
    for needle in "$@"; do
      case $needle in
        '!'*) if grep -qF -- "${needle#!}" <<<"$out"; then problems+=("output has '${needle#!}'"); fi ;;
        *) grep -qF -- "$needle" <<<"$out" || problems+=("output lacks '$needle'") ;;
      esac
    done
    if [ "${#problems[@]}" -eq 0 ]; then pass "$label $what"; else
      for needle in "${problems[@]}"; do fail "$label $what: $needle"; done; echo "$out" >&2; fi
  }
  g=$work/variant-glibc
  ubuntu_ldd='ldd (Ubuntu GLIBC 2.31-0ubuntu9.17) 2.31'
  libc_case "refuses glibc older than glibc_required (getconf), naming both" "$g" "glibc 2.31" "" refused \
    "this machine has glibc 2.31, and keystone $version needs glibc 2.34 or newer"
  libc_case "refuses glibc older than glibc_required (ldd fallback), naming both" "$g" "" "$ubuntu_ldd" refused \
    "this machine has glibc 2.31, and keystone $version needs glibc 2.34 or newer"
  libc_case "refuses musl, saying the binaries need glibc" "$g" "" "musl libc (x86_64)" refused \
    "musl libc" "need glibc 2.34 or newer"
  libc_case "installs on glibc between required and warns-below, with a warning" "$g" "glibc 2.35" "" installed \
    "warning: this machine has glibc 2.35" "built for glibc 2.39" "weak version"
  libc_case "installs on exactly glibc_required, with the warning" "$g" "glibc 2.34" "" installed \
    "warning: this machine has glibc 2.34"
  libc_case "installs on glibc 2.39 without a warning" "$g" "glibc 2.39" "" installed "!warning" "!refusing"
  libc_case "compares glibc versions numerically (2.100 is newer than 2.39)" "$g" "glibc 2.100" "" installed "!warning"
  libc_case "installs on an ldd answer when getconf fails" "$g" "" "ldd (GNU libc) 2.41" installed "!warning"
  libc_case "reads a distribution-branded GNU ldd banner (Gentoo), refusing an older glibc" "$g" "" \
    "ldd (Gentoo 2.31-r5 p12) 2.31" refused "this machine has glibc 2.31, and keystone $version needs glibc 2.34 or newer"
  libc_case "reads a distribution-branded GNU ldd banner (Gentoo), installing a newer glibc" "$g" "" \
    "ldd (Gentoo 2.39-r1 p3) 2.39" installed "!warning" "!refusing"
  libc_case "reads Gentoo's parenthesised patchset, refusing an older glibc" "$work/variant-glibc-same" "" \
    "ldd (Gentoo 2.38-r13 (patchset 13)) 2.38" refused "this machine has glibc 2.38, and keystone $version needs glibc 2.39 or newer"
  libc_case "reads Gentoo's parenthesised patchset, installing a newer glibc" "$g" "" \
    "ldd (Gentoo 2.39-r13 (patchset 13)) 2.39" installed "!warning" "!refusing"
  libc_case "does not take another ldd for glibc" "$g" "" "ldd version 2.31 (some other libc)" installed \
    "warning: cannot tell which C library"
  libc_case "does not take another libc's GNU-shaped ldd banner for glibc" "$g" "" "ldd (other libc) 2.31" installed \
    "warning: cannot tell which C library"
  libc_case "warns and installs when neither getconf nor ldd answers" "$g" "" "" installed \
    "warning: cannot tell which C library" "needs glibc 2.34 or newer"
  libc_case "refuses glibc 2.38 when the archive needs 2.39 outright" "$work/variant-glibc-same" \
    "glibc 2.38" "" refused "this machine has glibc 2.38, and keystone $version needs glibc 2.39 or newer"
  libc_case "refuses a BUILDINFO whose glibc_required is not a version" "$work/variant-glibc-bad" "glibc 99.0" "" refused \
    "not a version"
  libc_case "does not check an archive without glibc_required (0.2.1 and earlier)" "$work/variant-nofield" \
    "glibc 2.31" "" installed "!warning" "!refusing"
  libc_case "an archive without glibc_required whose binary does not run names the C library" \
    "$work/variant-nofield-broken" "glibc 2.31" "" refused "does not run on this machine (C library: glibc 2.31)"
  libc_case "an archive without glibc_required on musl names the C library" \
    "$work/variant-nofield-broken" "" "musl libc (x86_64)" refused "does not run on this machine (C library: musl)"

  # The same refusal for --system (as root it would write under /usr/local and
  # /etc/systemd/system): nothing under the prefix or the unit directory.
  fresh_home
  out=$(run "$shell" KEYSTONE_INSTALL_BASE_URL="file://$g" PREFIX="$home/usr" UNIT_DIR="$home/etc" FAKE_GETCONF="glibc 2.31" -- \
    --system --version "$version" --systemd server 2>&1) && status=0 || status=$?
  if [ "$status" -eq 1 ] && [ ! -e "$home/usr" ] && [ ! -e "$home/etc" ] && [ ! -s "$log" ] &&
    grep -qF "this machine has glibc 2.31, and keystone $version needs glibc 2.34 or newer" <<<"$out"; then
    pass "$label --system refuses an older glibc before placing anything"
  else
    fail "$label --system refuses an older glibc before placing anything"
    echo "$out" >&2
  fi
done

echo
if [ "$failures" -gt 0 ]; then
  echo "install.sh tests FAILED ($failures)" >&2
  exit 1
fi
echo "install.sh tests passed"
