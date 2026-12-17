#!/usr/bin/env bash
# ADR 0022 & ADR 0054: the project is Shardio Keystone (`keystone`). No tracked
# file may name the old project names (`mllm` or `capyctl`) outside the history
# set, which records the past, and the ADRs / migration notes that must name them.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

# Compiled messages must not embed the repository owner's address. Artifact
# privacy checks use a private denylist; this public URL shape catches accidental
# repository/site links earlier, including when that denylist is unavailable.
repository_urls='https?://(github\.com/[^/[:space:]"<>]+/(capyctl|keystone)|[^/[:space:]"<>]+\.github\.io/(capyctl|keystone))'
compiled_hits=$(git grep -n -I -E "$repository_urls" -- crates runtime web/src || true)
if [ -n "$compiled_hits" ]; then
  printf '%s\n' "$compiled_hits" >&2
  echo "check-name: compiled sources contain a repository-owner address; use a documentation title and path instead" >&2
  exit 1
fi

mllm_allowed=(
  'docs/plans/'
  'docs/specs/'
  'docs/design/adr/00[01][0-9]-'
  'docs/design/adr/002[01]-'
  'docs/design/adr/0022-rename-capyctl.md'
  'docs/design/adr/0054-rename-keystone.md'
  'docs/runbooks/f2-current-status.md'
  'docs/runbooks/archive/'
  'docs/operations/release-notes-0.1.0.md'
  'docs/changes/rename-keystone.md'
  'scripts/check-name.sh'
)
mllm_pattern=$(printf '^%s|' "${mllm_allowed[@]}")
mllm_pattern=${mllm_pattern%|}

capyctl_allowed=(
  'docs/plans/'
  'docs/specs/'
  'docs/design/adr/00[0-4][0-9]-'
  'docs/design/adr/005[0-4]-'
  'docs/design/milestones/'
  'docs/runbooks/'
  'docs/operations/release-notes-0\.[1-4]\.[0-9]+\.md'
  'docs/changes/rename-keystone.md'
  'scripts/check-name.sh'
)
capyctl_pattern=$(printf '^%s|' "${capyctl_allowed[@]}")
capyctl_pattern=${capyctl_pattern%|}

check_old_name() {
  local needle=$1 pattern=$2 hits paths
  hits=$(git grep -n -i -I "$needle" -- . | grep -Ev "$pattern" || true)
  # A tracked path may name it too, even with nothing inside.
  paths=$(git ls-files | grep -i "$needle" | grep -Ev "$pattern" || true)
  if [ -n "$paths" ]; then
    hits=$(printf '%s\n%s' "$hits" "${paths//$'\n'/$': (path)\n'}: (path)")
    hits=${hits#$'\n'}
  fi
  if [ -n "$hits" ]; then
    head -n 50 <<<"$hits" >&2
    echo "check-name: $(wc -l <<<"$hits") line(s) still name the old project name '$needle'" >&2
    exit 1
  fi
}

check_old_name 'mllm' "$mllm_pattern"
check_old_name 'capyctl' "$capyctl_pattern"
echo "check-name: ok"
