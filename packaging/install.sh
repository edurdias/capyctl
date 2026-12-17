#!/bin/sh
# Install keystone from a GitHub release.
#
#   curl -fsSL <install URL> | sh                      # latest release
#   curl -fsSL <install URL> | sh -s -- [OPTIONS]      # with options
#   sh install.sh [OPTIONS]                            # a downloaded copy
#
# Downloads keystone-<version>-linux-<arch>.tar.gz and the release's SHA256SUMS
# with curl, refuses on any checksum mismatch, and installs the one
# self-contained binary. Engines, engine Python environments, model weights
# and GPU drivers are never installed.
#
# The release binaries link glibc dynamically. Before installing, the script
# reads the glibc versions the archive's BUILDINFO records (glibc_required,
# glibc_warns_below; written by packaging/release.sh from the built binary)
# and refuses when this machine's C library is older than glibc_required or is
# not glibc. It warns and goes on when the version is between the two (the
# binary starts, but the loader prints a "weak version" warning each time) or
# cannot be determined (neither getconf nor ldd answers), and skips the check
# for archives whose BUILDINFO has no such field (0.2.1 and earlier): their
# binary is still run once before anything is placed.
#
# Options:
#   --version V     release to install, e.g. 0.4.0 (a leading "v" is
#                   accepted). Default: the latest release; a release
#                   candidate is installed only when named.
#   --system        install for every user: /usr/local/bin/keystone, units under
#                   /etc/systemd/system (needs root). Default: this user only,
#                   ~/.local/bin/keystone and ~/.config/systemd/user.
#   --systemd ROLE  also install the unit for ROLE (server, host or
#                   standalone) and reload systemd. The unit is not enabled
#                   or started.
#   --repo R        GitHub repository, OWNER/NAME (default below).
#   --uninstall     remove the binary, the shared files and the units this
#                   script installed. State directories are never touched.
#   -h, --help      this text.
#
# Fallbacks, for a private repository or a mirror:
#   gh                     used when the GitHub CLI is installed and logged in.
#   GITHUB_TOKEN           used with the GitHub API when set.
#   KEYSTONE_INSTALL_BASE_URL  a directory holding the release assets (https://
#                          or file://), used as is; needs --version.
#
# Environment: PREFIX overrides the install prefix (default ~/.local, or
# /usr/local with --system), UNIT_DIR the unit directory. SYSTEMCTL names the
# systemctl to run (tests).
# POSIX sh; shellcheck-clean.

# Packaging design: ADR 0001 (one self-contained binary per architecture).
set -eu

repo=shardiolabs/keystone
version=
scope=user
role=
action=install

say() { printf '%s\n' "$*"; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
usage() {
  # Piped into sh, $0 is the shell, not this file.
  if [ -r "$0" ] && head -n 2 "$0" | grep -q 'Install keystone'; then
    sed -n '2,47p' "$0" | sed 's/^# \{0,1\}//'
  else
    say "usage: install.sh [--version V] [--system] [--systemd ROLE] [--repo OWNER/NAME] | --uninstall [--system]"
  fi
}

while [ $# -gt 0 ]; do
  case $1 in
    --version) [ $# -ge 2 ] || die "--version needs a value"; version=$2; shift 2 ;;
    --version=*) version=${1#*=}; shift ;;
    --system) scope=system; shift ;;
    --systemd) [ $# -ge 2 ] || die "--systemd needs a role"; role=$2; shift 2 ;;
    --systemd=*) role=${1#*=}; shift ;;
    --repo) [ $# -ge 2 ] || die "--repo needs a value"; repo=$2; shift 2 ;;
    --repo=*) repo=${1#*=}; shift ;;
    --uninstall) action=uninstall; shift ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown option: $1 (see --help)" ;;
  esac
done

case $role in
  '' | server | host | standalone) ;;
  *) die "--systemd takes server, host or standalone, not '$role'" ;;
esac
version=${version#v}

if [ "$scope" = system ]; then
  prefix=${PREFIX:-/usr/local}
  unit_dir=${UNIT_DIR:-/etc/systemd/system}
  systemctl_scope=
else
  [ -n "${HOME:-}" ] || die "HOME is not set"
  prefix=${PREFIX:-$HOME/.local}
  unit_dir=${UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}
  systemctl_scope=--user
fi
bin_dir=$prefix/bin
share_dir=$prefix/share/keystone
# What this script installed, so --uninstall removes exactly that.
record=$share_dir/installed-files

systemctl_bin=${SYSTEMCTL:-systemctl}
reload_systemd() {
  if command -v "$systemctl_bin" >/dev/null 2>&1; then
    # shellcheck disable=SC2086  # the scope flag is empty or one word
    "$systemctl_bin" $systemctl_scope daemon-reload ||
      say "warning: systemctl daemon-reload failed; run it yourself"
  fi
}

if [ "$action" = uninstall ]; then
  [ -f "$record" ] || die "nothing installed by install.sh under $prefix ($record missing)"
  while IFS= read -r path; do
    case $path in
      "$bin_dir"/keystone | "$unit_dir"/keystone-*.service) rm -f "$path" && say "removed $path" ;;
      *) say "skipped unexpected entry: $path" ;;
    esac
  done <"$record"
  rm -rf "$share_dir"
  say "removed $share_dir"
  reload_systemd
  say "state directories (for example ~/.local/state/keystone or /var/lib/keystone) were kept"
  exit 0
fi

case $(uname -s) in
  Linux) os=linux ;;
  *) die "unsupported OS $(uname -s); releases are built for Linux" ;;
esac
case $(uname -m) in
  x86_64 | amd64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) die "unsupported architecture $(uname -m)" ;;
esac

if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | cut -c1-64; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | cut -c1-64; }
else
  die "neither sha256sum nor shasum is available; cannot verify the download"
fi

# This machine's C library, from getconf and then ldd, which every glibc
# system has and musl's ldd identifies itself. Sets libc_kind (glibc, musl or
# unknown) and, for glibc, libc_version (for example 2.39).
is_version() { printf '%s\n' "$1" | grep -Eq '^[0-9]+(\.[0-9]+)+$'; }
detect_libc() {
  libc_kind=unknown
  libc_version=
  out=$(getconf GNU_LIBC_VERSION 2>/dev/null) || out=
  case $out in
    "glibc "*)
      if is_version "${out#glibc }"; then libc_kind=glibc; libc_version=${out#glibc }; return 0; fi ;;
  esac
  command -v ldd >/dev/null 2>&1 || return 0
  # musl's ldd prints its banner on stderr and exits non-zero.
  out=$(ldd --version 2>&1 | head -n 1) || out=
  case $out in
    *musl*) libc_kind=musl ;;
    *)
      # GNU's ldd script prints "ldd (<package banner>) <version>": Ubuntu's
      # banner is "Ubuntu GLIBC 2.39-0ubuntu8.3", a source build's is "GNU libc",
      # Gentoo's "Gentoo 2.38-r13 (patchset 13)" includes nested parentheses.
      # Require a GNU identifier or Gentoo's banner, not just the output shape.
      if printf '%s\n' "$out" | grep -Eq '^ldd \(([^)]*(GNU libc|GNU C Library|GLIBC)[^)]*|Gentoo [0-9].*)\) [0-9]+(\.[0-9]+)+$'; then
        libc_kind=glibc
        libc_version=${out##* }
      fi ;;
  esac
}

# Whether version $1 is older than $2, comparing numeric fields from the left.
version_lt() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    na = split(a, x, /[.]/); nb = split(b, y, /[.]/); n = na > nb ? na : nb
    for (i = 1; i <= n; i++) {
      if (x[i] + 0 < y[i] + 0) exit 0
      if (x[i] + 0 > y[i] + 0) exit 1
    }
    exit 1 }'
}

have_gh() { command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; }

tmp=$(mktemp -d "${TMPDIR:-/tmp}/keystone-install.XXXXXX")
trap 'rm -rf "$tmp"' EXIT INT TERM

# The GitHub API's JSON, one value per line, without a JSON tool: the asset
# "url" precedes its "name" within each asset object.
asset_api_url() { # $1 release JSON, $2 asset name
  tr ',' '\n' <"$1" | tr '{' '\n' | tr '}' '\n' | awk -v want="\"name\":\"$2\"" '
    { gsub(/^[ \t]+|[ \t]+$/, ""); gsub(/": "/, "\":\"") }
    index($0, "\"url\":\"") == 1 && index($0, "/releases/assets/") { url = substr($0, 8, length($0) - 8) }
    $0 == want && url != "" { print url; exit }'
}

curl_get() { # $1 url, $2 output, [$3 accept header]
  if [ -n "${GITHUB_TOKEN:-}" ] && [ "${1#https://api.github.com/}" != "$1" ]; then
    curl -fsSL --proto '=https' -H "Authorization: Bearer $GITHUB_TOKEN" \
      -H "Accept: ${3:-application/vnd.github+json}" -o "$2" "$1"
  else
    curl -fsSL -o "$2" "$1"
  fi
}

# GitHub's "latest release" is the newest published release that is not a
# pre-release; drafts and pre-releases (every 0.x release candidate) never
# qualify, so without --version they cannot be found.
no_latest="GitHub's latest release skips pre-releases and drafts, so while $repo has only pre-releases (release candidates) name one with --version, for example --version v0.1.0"
if [ -z "$version" ]; then
  if [ -n "${KEYSTONE_INSTALL_BASE_URL:-}" ]; then
    die "--version is required with KEYSTONE_INSTALL_BASE_URL"
  elif have_gh; then
    tag=$(gh release view -R "$repo" --json tagName --jq .tagName) ||
      die "no latest release found in $repo: $no_latest"
  else
    if [ -n "${GITHUB_TOKEN:-}" ]; then
      access="or GITHUB_TOKEN cannot read $repo"
    else
      access="or $repo is private: run \`gh auth login\` or set GITHUB_TOKEN"
    fi
    curl_get "https://api.github.com/repos/$repo/releases/latest" "$tmp/latest.json" ||
      die "cannot read the latest release of $repo: $no_latest; $access"
    tag=$(tr ',' '\n' <"$tmp/latest.json" | sed -n 's/^[{ ]*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)
  fi
  [ -n "$tag" ] || die "could not determine the latest release; pass --version"
  version=${tag#v}
fi
tag=v$version
name=keystone-$version-$os-$arch
tarball=$name.tar.gz

say "installing keystone $version ($os-$arch) from $repo"
if [ -n "${KEYSTONE_INSTALL_BASE_URL:-}" ]; then
  base=${KEYSTONE_INSTALL_BASE_URL%/}
  curl -fsSL -o "$tmp/$tarball" "$base/$tarball" || die "cannot download $base/$tarball"
  curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" || die "cannot download $base/SHA256SUMS"
elif have_gh; then
  gh release download "$tag" -R "$repo" -D "$tmp" -p "$tarball" -p SHA256SUMS ||
    die "cannot download $tarball from release $tag of $repo"
elif [ -n "${GITHUB_TOKEN:-}" ]; then
  curl_get "https://api.github.com/repos/$repo/releases/tags/$tag" "$tmp/release.json" ||
    die "release $tag not found in $repo (or the token cannot read it)"
  for asset in "$tarball" SHA256SUMS; do
    url=$(asset_api_url "$tmp/release.json" "$asset")
    [ -n "$url" ] || die "release $tag has no asset $asset"
    curl_get "$url" "$tmp/$asset" application/octet-stream || die "cannot download $asset"
  done
else
  base=https://github.com/$repo/releases/download/$tag
  for asset in "$tarball" SHA256SUMS; do
    curl -fsSL -o "$tmp/$asset" "$base/$asset" ||
      die "cannot download $base/$asset (private repository? set GITHUB_TOKEN or log in with gh)"
  done
fi

# Refuse anything SHA256SUMS does not vouch for, byte for byte.
want=$(awk -v f="$tarball" '$2 == f || $2 == "*" f { print $1; exit }' "$tmp/SHA256SUMS")
[ -n "$want" ] || die "SHA256SUMS lists no $tarball; refusing to install"
got=$(sha256 "$tmp/$tarball")
[ "$got" = "$want" ] || die "checksum mismatch for $tarball (expected $want, got $got); refusing to install"
say "verified $tarball sha256:$got"

# SPEC §15.2 / T03: extraction and installation use the same public modes,
# even when the invoking shell has a restrictive or permissive umask.
umask 022
tar -xzf "$tmp/$tarball" -C "$tmp" --no-same-owner
pkg=$tmp/$name
{ [ -f "$pkg/bin/keystone" ] && [ -f "$pkg/SHA256SUMS" ]; } || die "$tarball does not hold $name/bin/keystone"
# The archive's own manifest: every file it ships.
buildinfo_verified=false
while read -r sum path; do
  [ "$(sha256 "$pkg/$path")" = "$sum" ] || die "$path in $tarball does not match its SHA256SUMS; refusing to install"
  [ "$path" != BUILDINFO ] || buildinfo_verified=true
done <"$pkg/SHA256SUMS"
[ "$buildinfo_verified" = true ] ||
  die "$tarball does not list BUILDINFO in its SHA256SUMS; refusing to install"
# The release binary links glibc dynamically. BUILDINFO, which the manifest
# above has just vouched for, records the glibc versions this binary needs
# (packaging/release.sh reads them from the built binary): below
# glibc_required the loader refuses to start it, and below glibc_warns_below it
# starts it but prints a "weak version" warning on every start. An archive
# without the field (0.2.1 and earlier) is not guessed at; running it just
# below is what then refuses a machine it cannot start on.
detect_libc
libc_desc=$libc_kind
if [ "$libc_kind" = glibc ]; then libc_desc="glibc $libc_version"; fi
# A missing or unreadable BUILDINFO is an error, never an archive without the
# fields: it must be listed in the manifest checked above and be readable.
buildinfo=$(cat "$pkg/BUILDINFO") || die "cannot read BUILDINFO in $tarball; refusing to install"
glibc_required=$(printf '%s\n' "$buildinfo" | sed -n 's/^glibc_required: *//p' | head -n 1)
glibc_warns_below=$(printf '%s\n' "$buildinfo" | sed -n 's/^glibc_warns_below: *//p' | head -n 1)
if [ -n "$glibc_required" ]; then
  is_version "$glibc_required" || die "$tarball records glibc_required '$glibc_required', not a version; refusing to install"
  : "${glibc_warns_below:=$glibc_required}"
  is_version "$glibc_warns_below" || die "$tarball records glibc_warns_below '$glibc_warns_below', not a version; refusing to install"
  case $libc_kind in
    musl) die "this machine uses musl libc, and Keystone's release binaries need glibc $glibc_required or newer; refusing to install" ;;
    glibc)
      if version_lt "$libc_version" "$glibc_required"; then
        die "this machine has glibc $libc_version, and keystone $version needs glibc $glibc_required or newer; refusing to install"
      elif version_lt "$libc_version" "$glibc_warns_below"; then
        say "warning: this machine has glibc $libc_version and keystone $version was built for glibc $glibc_warns_below or newer; it starts, but the loader prints \"weak version \`GLIBC_$glibc_warns_below' not found\" each time"
      fi ;;
    *) say "warning: cannot tell which C library this machine has (neither getconf nor ldd said); going on, but keystone $version needs glibc $glibc_required or newer and will not start without it" ;;
  esac
fi
reported=$("$pkg/bin/keystone" --version) ||
  die "the downloaded binary does not run on this machine (C library: $libc_desc); see https://github.com/shardiolabs/keystone/blob/main/docs/guide/install.md for the systems it supports"
[ "$reported" = "keystone $version" ] || die "the downloaded binary reports '$reported', not keystone $version"

mkdir -p "$bin_dir" "$share_dir"
# Replace the binary atomically: a running role keeps its open executable.
cp "$pkg/bin/keystone" "$bin_dir/.keystone.new.$$"
chmod 0755 "$bin_dir/.keystone.new.$$"
mv -f "$bin_dir/.keystone.new.$$" "$bin_dir/keystone"
# Earlier releases also kept a copy of the guides in docs/; the guides
# now live on the project site.
rm -rf "$share_dir/packaging" "$share_dir/docs"
cp -R "$pkg/packaging" "$share_dir/"
cp "$pkg/BUILDINFO" "$share_dir/BUILDINFO"
if [ -f "$pkg/LICENSE" ]; then cp "$pkg/LICENSE" "$share_dir/LICENSE"; fi
printf '%s\n' "$bin_dir/keystone" >"$record.tmp"
if [ -f "$record" ]; then
  grep -x "$unit_dir/keystone-.*\\.service" "$record" >>"$record.tmp" || true
fi
say "installed $bin_dir/keystone ($reported)"

if [ -n "$role" ]; then
  unit=keystone-$role.service
  mkdir -p "$unit_dir"
  source_unit=$share_dir/packaging/systemd/$scope/$unit
  # The packaged units name the default binary (/usr/local, ~/.local);
  # point them at this install, so a PREFIX elsewhere is honoured.
  sed -e "s#^ExecStart=[^ ]*/bin/keystone #ExecStart=$bin_dir/keystone #" \
    "$source_unit" >"$unit_dir/.$unit.new"
  chmod 0644 "$unit_dir/.$unit.new"
  mv -f "$unit_dir/.$unit.new" "$unit_dir/$unit"
  printf '%s\n' "$unit_dir/$unit" >>"$record.tmp"
  say "installed $unit_dir/$unit (not enabled)"
  if [ "$scope" = user ]; then
    # The user units keep state in StateDirectory=keystone (~/.local/state/keystone).
    # systemd 254 and later, finding that missing while ~/.config/keystone (where
    # the units read <role>.yaml and <role>.env) exists, assumes the pre-254
    # layout and makes ~/.local/state/keystone a symlink to ~/.config/keystone; state
    # then lands in the configuration directory, behind a symlink the roles'
    # identity rules refuse (found live 2026-09-24). An empty owner-only
    # directory made now prevents that; nothing in it is ever touched.
    state_root=${XDG_STATE_HOME:-$HOME/.local/state}/keystone
    if [ -L "$state_root" ]; then
      say "warning: $state_root is a symlink (systemd's pre-254 compatibility link?); the roles refuse state behind it. Stop the unit, remove the link, and run this installer again."
    elif [ ! -e "$state_root" ]; then
      (umask 077 && mkdir -p "$state_root") && chmod 0700 "$state_root"
      say "created $state_root (0700) for the unit's state"
    fi
  fi
  reload_systemd
fi
sort -u "$record.tmp" >"$record"
rm -f "$record.tmp"

case ":${PATH:-}:" in
  *":$bin_dir:"*) ;;
  *) say "note: $bin_dir is not on PATH" ;;
esac
say "next: https://github.com/shardiolabs/keystone/blob/main/docs/guide/install.md"
