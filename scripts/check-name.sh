#!/usr/bin/env bash
# ADR 0022: the project is CapyCTL (`capyctl`). No tracked file may name the
# old project name outside the history set, which records the past, and the
# two places that must name it (ADR 0022 and the 0.1.0 upgrade note).
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

# Compiled messages must not embed the repository owner's address. Artifact
# privacy checks use a private denylist; this public URL shape catches accidental
# repository/site links earlier, including when that denylist is unavailable.
repository_urls='https?://(github\.com/[^/[:space:]"<>]+/capyctl|[^/[:space:]"<>]+\.github\.io/capyctl)'
compiled_hits=$(git grep -n -I -E "$repository_urls" -- crates runtime web/src || true)
if [ -n "$compiled_hits" ]; then
  printf '%s\n' "$compiled_hits" >&2
  echo "check-name: compiled sources contain a repository-owner address; use a documentation title and path instead" >&2
  exit 1
fi

allowed=(
  'docs/plans/'
  'docs/specs/'
  'docs/design/adr/00[01][0-9]-'
  'docs/design/adr/002[01]-'
  'docs/design/adr/0022-rename-capyctl.md'
  'docs/runbooks/f2-current-status.md'
  'docs/runbooks/archive/'
  'docs/operations/release-notes-0.1.0.md'
  'scripts/check-name.sh'
)
pattern=$(printf '^%s|' "${allowed[@]}")
pattern=${pattern%|}

hits=$(git grep -n -i -I 'mllm' -- . | grep -Ev "$pattern" || true)
# A tracked path may name it too, even with nothing inside.
paths=$(git ls-files | grep -i 'mllm' | grep -Ev "$pattern" || true)
if [ -n "$paths" ]; then
  hits=$(printf '%s\n%s' "$hits" "${paths//$'\n'/$': (path)\n'}: (path)")
  hits=${hits#$'\n'}
fi
if [ -n "$hits" ]; then
  head -n 50 <<<"$hits" >&2
  echo "check-name: $(wc -l <<<"$hits") line(s) still name the old project name" >&2
  exit 1
fi
echo "check-name: ok"
