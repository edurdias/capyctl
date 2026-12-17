#!/usr/bin/env bash
# The shipped binary must carry no test engine.
#
# The Fake engine, the fake launcher and their fixtures live in keystone-testkit,
# which every other crate reaches only through [dev-dependencies]. This check is
# what keeps that true after a careless edit: a release build carrying the Fake
# would ship a lane in which a deployment reports Ready with no engine behind it.
#
# The release profile strips symbol names, so the search is for what a linked-in
# fake still leaves behind — panic locations naming its source files and the
# identifiers it prints. The matches are collected rather than piped into
# `grep -q`, because a quiet grep closes the pipe early and `pipefail` would then
# read the writer's broken pipe as "nothing found".
#
# Run from the workspace root. It honours CARGO_TARGET_DIR, so the matrix
# harness (`scripts/live/matrix/sync.sh build`) checks the very binary it built
# on control-host as well as on each Spark. It replaces the check the removed live
# runner made for live_vllm.rs L10 (matrix row M75 is the other half).
set -euo pipefail

cargo build --release --bin keystone --offline

artifacts=$(strings "${CARGO_TARGET_DIR:-target}/release/keystone" |
  grep -E "FakeEngine|FakeLauncher|keystone_testkit|keystone-testkit|src/fake/|fake-engine|fake-lifecycle" || true)
if [ -n "$artifacts" ]; then
  echo "release binary contains test artifacts:" >&2
  echo "$artifacts" >&2
  exit 1
fi

tree=$(cargo tree -p keystone-cli -e normal --offline)
if grep -q "keystone-testkit" <<<"$tree"; then
  echo "keystone-testkit is a normal dependency" >&2
  exit 1
fi

echo "release binary clean"
