# shellcheck shell=bash
# BIN is consumed by the sourcing driver's cli and role_up helpers.
# shellcheck disable=SC2034
# Sourced by remote.sh. Stages never reboot and never change the host identity.
# CLI syntax is shared by the v0.1.12 and v0.2.0 grammar and guide/deploy.md.

ab_fixture() { # name residency [profile [lmcache]]
  mkdir -p "$ROOT/deployments" || return
  python3 - "$ROOT/deployments/$1.json" "$1" "$2" "$MODEL_PATH" "$MODEL_REV" "${3:-rental-sglang}" "${4:-}" <<'PY'
import json, pathlib, re, sys
path, name, residency, model_path, revision, profile, lmcache = sys.argv[1:]
if not re.fullmatch(r"[0-9a-f]{40}", revision):
    raise SystemExit("MODEL_REV must be a pinned 40-character commit")
if not pathlib.Path(model_path).is_absolute() or not pathlib.Path(model_path).is_dir():
    raise SystemExit("MODEL_PATH must name the prefetched absolute model directory")
doc = {"name": name, "engine": profile,
       "model": model_path, "residency": residency,
       "lifecycle": {"activation": "explicit"},
       "timeouts": {"initialize": "600s", "wake": "600s"},
       "engine_config": {"context_length": 4096, "max_concurrent_requests": 1}}
if lmcache:
    doc["lmcache"] = lmcache
    doc["lmcache_pool"] = "4GiB"
with open(path, "w") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
PY
  local result=$?
  [ "$result" -eq 0 ] || return "$result"
  printf '%s\t%s\n' "$MODEL_REPO" "$MODEL_REV" > "$EVIDENCE/$1-model-source.tsv"
}

ab_start() { # name label
  capture "$2-start" cli start deployment "$1" --wait || return
  ready "$1" "$2" || return
  evidence "$2" "$1"
}

ab_stop() { # name label: old CLI has no stop --wait
  capture "$2-stop" cli stop deployment "$1" || return
  ready "$1" "$2-stopped" stopped || return
  evidence "$2-stopped" "$1"
}

ab_park() { # name label
  capture "$2-park" cli park deployment "$1" || return
  ready "$1" "$2-parked" parked || return
  evidence "$2-parked" "$1"
}

ab_backup() { # label; caller has stopped the role (SQLite and sidecars copied together)
  local label=$1
  mkdir -p "$ROOT/backups/$label" || return
  state_snapshot "$EVIDENCE/$label-state-before.json" || return
  capture "$label-backup" tar -C "$ROOT" -cpf "$ROOT/backups/$label/state-config.tar" state config || return
  chmod 600 "$ROOT/backups/$label/state-config.tar" || return
  capture "$label-backup-sha256" sha256sum "$ROOT/backups/$label/state-config.tar" || return
  state_snapshot "$EVIDENCE/$label-state-after.json" || return
  cmp -s "$EVIDENCE/$label-state-before.json" "$EVIDENCE/$label-state-after.json" || return
  record "$label" A pass 'Stopped state and configuration backed up before migration'
}

ab_reboot_baseline() { # half stopped-evidence-label; role must already be stopped
  local half=$1
  if ! python3 "$SESSION_ROOT/live/reboot.py" baseline "$EVIDENCE" "$ROOT/state" "$half" "$2"; then
    record "a-$half-trial" A invalid 'MASKED: stopped revision/inventory/GPU baseline unavailable; reboot refused'
    return 1
  fi
}

ab_reboot_barrier() { # half; never start a role before three prompt matching GPU samples
  local half=$1
  if ! python3 "$SESSION_ROOT/live/reboot.py" barrier "$EVIDENCE" "$half"; then
    record "a-$half-trial" A invalid 'MASKED: GPU identity/numeric telemetry not stable within 180 seconds after SSH; role not started'
    return 1
  fi
}

ab_reboot_guard() { # half; inspect the retained revision before any plain Start
  local half=$1 rc=0 same=invalid
  capture "a-$half-prestart-inspect" cli inspect deployment rental-a --json || rc=$?
  evidence "a-$half-prestart" rental-a || rc=$?
  if [ "$rc" -eq 0 ]; then
    python3 "$SESSION_ROOT/live/reboot.py" guard "$EVIDENCE" "$ROOT/state" "$half" || rc=$?
    same=$(python3 - "$EVIDENCE/a-$half-guard.json" <<'PY'
import json, sys
try:
    value = json.load(open(sys.argv[1]))
    print("pass" if value.get("memorydomains_same") and value.get("discrete_domains_present") else "invalid")
except (OSError, ValueError):
    print("invalid")
PY
    ) || return
  fi
  record "a-$half-memorydomains_same" A "$same" 'Compare preboot/post-role domain id and kind; require gpu0=device and system=host; capacities retained as evidence'
  if [ "$rc" -ne 0 ]; then
    record "a-$half-trial" A invalid 'MASKED: accepted revision, effective fingerprint, stored inventory digest, memory domains or current role warnings changed; no plain Start attempted'
    return "$rc"
  fi
  record "a-$half-reboot-guard" A pass 'Unmasked retained accepted revision/fingerprint/inventory digest and discrete memory domains; current role log checked before plain Start'
}

stage_a_old_before() {
  BIN=$OLD_BIN
  capture a-old-version cli version || return
  ab_fixture rental-a restart_only || return
  role_up || return
  capture a-old-engine-add cli engine add "$SG_ENV" --name rental-sglang || return
  capture a-old-deploy cli deploy model --file "$ROOT/deployments/rental-a.json" || return
  ab_start rental-a a-old-before || return
  chat rental-a a-old-before || return
  # Persist both Ready and confirmed stopped evidence before the reboot boundary.
  ab_stop rental-a a-old-before || return
  role_down || return
  ab_reboot_baseline old a-old-before-stopped || return
  record a-old-before A pass '0.1.12 Ready then deployment stopped and role stopped; reboot next'
}

ab_old_attempt() { # label: deliberately observational; never blocks the second attempt
  local label=$1 rc=0 state_rc=0 evidence_rc=0
  capture "$label-start" cli start deployment rental-a --wait || rc=$?
  if [ "$rc" -eq 0 ]; then
    ready rental-a "$label" || state_rc=$?
  else
    capture "$label-status" cli status deployment rental-a --json || state_rc=$?
  fi
  evidence "$label" rental-a || evidence_rc=$?
  record "$label" A observed "Plain start exit=$rc status/ready exit=$state_rc evidence exit=$evidence_rc; no reapplication"
}

stage_a_old_after() {
  BIN=$OLD_BIN
  ab_reboot_barrier old || return
  role_up || return
  ab_reboot_guard old || return
  # Issue 302's latest correction requires a real reboot with the same hostname.
  # A second plain Start is an observation, not an assumed workaround or a pass.
  ab_old_attempt a-old-first
  ab_old_attempt a-old-second
  # Only now refresh the accepted revision against this boot's inventory.
  capture a-old-before-reapply cli inspect deployment rental-a --json || return
  local revision
  revision=$(python3 - "$EVIDENCE/a-old-before-reapply.out" <<'PY'
import json, re, sys
v = json.load(open(sys.argv[1]))
r = v.get("revision")
if not isinstance(r, str) or not re.fullmatch(r"[1-9][0-9]*", r):
    raise SystemExit("inspect deployment did not provide a positive current revision")
print(r)
PY
  ) || return
  capture a-old-reapply cli deploy model --file "$ROOT/deployments/rental-a.json" --revision "$revision" || return
  ab_start rental-a a-old-reapplied || return
  chat rental-a a-old-reapplied || return
  ab_stop rental-a a-old-reapplied || return
  role_down || return
  record a-old-after A pass 'Both plain starts recorded before reapply; reapplied deployment reached Ready and stopped'
}

stage_a_upgrade() {
  ab_backup a-upgrade || return
  BIN=$NEW_BIN
  capture a-new-version cli version || return
  role_up || return
  # No redeploy: migrate retained stopped state, then start the kept revision.
  ab_start rental-a a-upgrade || return
  chat rental-a a-upgrade || return
  ab_stop rental-a a-upgrade || return
  role_down || return
  ab_reboot_baseline new a-upgrade-stopped || return
  record a-upgrade A pass 'Selected upgrade release migrated retained state, Ready then stopped; reboot next'
}

stage_a_new_after() {
  BIN=$NEW_BIN
  ab_reboot_barrier new || return
  role_up || return
  ab_reboot_guard new || return
  ab_start rental-a a-new-first || return
  chat rental-a a-new-first || return
  ab_stop rental-a a-new-after || return
  role_down || return
  record a-new-after A pass 'First plain start after reboot Ready without reapplication'
}

stage_a_adopt_before() {
  BIN=$NEW_BIN
  ensure_adopt_environment || return
  role_up || return
  capture a-adopt-engine-add cli engine add "$SG_ADOPT_ENV" --name rental-sglang-adopt || return
  ab_fixture rental-adopt restart_only rental-sglang-adopt required || return
  capture a-adopt-deploy cli deploy model --file "$ROOT/deployments/rental-adopt.json" || return
  ab_start rental-adopt a-adopt-before || return
  chat rental-adopt a-adopt-before || return
  ab_park rental-adopt a-adopt-before || return
  # Do not drain, stop, delete or reapply the parked deployment.
  role_down || return
  record a-adopt-before A pass 'restart_only parked deployment retained with role down; reboot next'
}

stage_a_adopt_after() {
  BIN=$NEW_BIN
  role_up || return
  ready rental-adopt a-adopt-retained parked || return
  evidence a-adopt-retained rental-adopt || return
  # Start wakes the adopted parked revision; no document is submitted here.
  ab_start rental-adopt a-adopt-wake || return
  chat rental-adopt a-adopt-wake || return
  ab_stop rental-adopt a-adopt-after || return
  role_down || return
  record a-adopt-after A pass 'Adopted restart-parked revision woke after reboot without redeployment'
}

ab_preflight() { # label expected-ownership expected-exit
  local label=$1 expected=$2 expected_exit=$3 rc=0
  state_snapshot "$EVIDENCE/$label-before.json" || return
  capture "$label" cli preflight --role standalone --json || rc=$?
  state_snapshot "$EVIDENCE/$label-after.json" || return
  if [ "$expected" = observed_unheld ] &&
      ! cmp -s "$EVIDENCE/$label-before.json" "$EVIDENCE/$label-after.json"; then
    record "$label" B fail 'Preflight changed the state snapshot'
    return 1
  fi
  [ "$rc" -eq "$expected_exit" ] || {
    record "$label" B fail "Preflight exit=$rc expected=$expected_exit"
    return 1
  }
  python3 - "$EVIDENCE/$label.out" "$expected" <<'PY'
import json, sys
v = json.load(open(sys.argv[1]))
if v.get("ownership", {}).get("state") != sys.argv[2]:
    raise SystemExit("preflight ownership state did not match expectation")
PY
  local result=$?
  [ "$result" -eq 0 ] || return "$result"
  if [ "$expected" = observed_unheld ]; then
    record "$label" B pass "Preflight ownership=$expected exit=$rc; stopped state snapshot unchanged"
  else
    record "$label" B pass "Preflight ownership=$expected exit=$rc; running snapshots retained as diagnostics"
  fi
}

stage_b() {
  BIN=$RELEASE_BIN
  capture b-version cli version || return
  if [ "$RELEASE_VERSION" != 0.2.0 ]; then
    # Inspect stopped old state using the release binary before its first startup.
    ab_preflight b-preflight-stopped observed_unheld 0 || return
    ab_backup b-upgrade || return
  else
    record b-preflight B skip '0.2.0 does not expose preflight; no later published release selected'
  fi
  role_up || return
  if [ "$RELEASE_VERSION" != 0.2.0 ]; then
    ab_preflight b-preflight-running held 6 || return
  fi
  capture b-engine-add cli engine add "$SG_ENV" --name rental-sglang-b --deep-park enabled || return
  record b-engine-profile B pass 'Registered separate rental-sglang-b profile with explicit deep park enabled; A profile unchanged'
  ab_fixture rental-b deep rental-sglang-b || return
  capture b-deploy cli deploy model --file "$ROOT/deployments/rental-b.json" || return
  ab_start rental-b b-ready || return
  chat rental-b b-ready || return
  ab_park rental-b b || return
  ab_start rental-b b-wake || return
  chat rental-b b-wake || return
  capture b-status cli status deployment rental-b --json || return
  evidence b-final rental-b || return
  ab_stop rental-b b-final || return
  role_down || return
  record b B pass 'Selected published release Ready/chat/park/wake/status'
}
