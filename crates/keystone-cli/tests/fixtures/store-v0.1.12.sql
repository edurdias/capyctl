-- SPEC §13.2 / T04 T33: empty stamp-58 schema compatible with 0.1.12.
-- Captured with today's unchanged migrations::apply_through(..., 58),
-- including Rust-side DDL; this is not a dump from a released binary.
-- The event incarnation is a fixed test value; application tables are empty.
BEGIN TRANSACTION;
CREATE TABLE active_switches(
  switch_id TEXT PRIMARY KEY,
  target_deployment TEXT NOT NULL,
  host_id TEXT,
  victims_json TEXT NOT NULL CHECK(json_valid(victims_json)),
  phase TEXT NOT NULL CHECK(phase IN ('planned','admission_closed','released')),
  evicting INTEGER NOT NULL DEFAULT 0 CHECK(evicting IN (0,1))
);
CREATE TABLE approved_host_publications (
 host_id TEXT PRIMARY KEY REFERENCES enrolled_hosts(host_id),
 config_json TEXT NOT NULL, boot_id TEXT NOT NULL, fingerprint TEXT NOT NULL,
 received_at_ms INTEGER NOT NULL CHECK(received_at_ms>=0)
);
CREATE TABLE checkpoint_digests (
 deployment_id TEXT NOT NULL, revision INTEGER NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('pending','recorded','mismatch','unusable')),
 host_id TEXT NOT NULL,
 expected TEXT,
 digest TEXT,
 weights_bytes INTEGER CHECK(weights_bytes IS NULL OR weights_bytes>=0),
 provisional INTEGER NOT NULL CHECK(provisional IN (0,1)),
 diagnostic TEXT,
 updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms>=0), state_slot_bytes INTEGER
               CHECK(state_slot_bytes IS NULL OR state_slot_bytes>0), provenance TEXT
               CHECK(provenance IS NULL OR provenance IN ('measured','fetched','declared_trusted')), model_type TEXT
                   CHECK(model_type IS NULL OR length(model_type) BETWEEN 1 AND 128),
 PRIMARY KEY(deployment_id,revision),
 FOREIGN KEY(deployment_id,revision) REFERENCES effective_revisions(deployment_id,revision),
 CHECK((state='pending') = (digest IS NULL)),
 CHECK((state IN ('recorded','mismatch')) = (weights_bytes IS NOT NULL))
);
CREATE TABLE checkpoint_host_digests(
           deployment_id TEXT NOT NULL REFERENCES deployments(id),
           revision INTEGER NOT NULL CHECK(revision>0),
           host_id TEXT NOT NULL CHECK(length(host_id)>0),
           digest TEXT NOT NULL,
           recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0),
           PRIMARY KEY(deployment_id,revision,host_id));
CREATE TABLE checkpoint_sizes(
  deployment_id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision>=1),
  host_id TEXT NOT NULL,
  weights_bytes INTEGER NOT NULL CHECK(weights_bytes>=0),
  sized_at_ms INTEGER NOT NULL CHECK(sized_at_ms>=0), model_type TEXT
                   CHECK(model_type IS NULL OR length(model_type) BETWEEN 1 AND 128),
  PRIMARY KEY(deployment_id,revision)
);
CREATE TABLE command_receipts(
  principal_id TEXT NOT NULL,
  command_scope TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  request_hash TEXT NOT NULL,
  operation_id TEXT NOT NULL REFERENCES operations(id),
  response_json TEXT NOT NULL,
  PRIMARY KEY(principal_id,command_scope,idempotency_key)
);
CREATE TABLE coordinator_session(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    epoch INTEGER NOT NULL CHECK(epoch>=0),
    session_id TEXT NOT NULL
);
INSERT INTO "coordinator_session" VALUES(1,0,'');
CREATE TABLE deployment_attempts(
  deployment_id TEXT NOT NULL REFERENCES deployments(id),
  revision INTEGER NOT NULL CHECK(revision > 0),
  generation INTEGER NOT NULL CHECK(generation > 0),
  attempts INTEGER NOT NULL CHECK(attempts >= 0),
  last_attempt_ms INTEGER NOT NULL CHECK(last_attempt_ms >= 0), instance_index INTEGER NOT NULL DEFAULT 0 CHECK(instance_index>=0),
  PRIMARY KEY(deployment_id, revision, generation)
);
CREATE TABLE deployment_instances(
  deployment_id TEXT NOT NULL REFERENCES deployments(id),
  instance_index INTEGER NOT NULL CHECK(instance_index BETWEEN 0 AND 63),
  host_id TEXT,
  device_json TEXT CHECK(device_json IS NULL OR json_valid(device_json)),
  generation INTEGER CHECK(generation IS NULL OR generation>=1),
  state TEXT NOT NULL DEFAULT 'active' CHECK(state IN ('active','retiring')),
  operator_stopped INTEGER NOT NULL DEFAULT 0 CHECK(operator_stopped IN (0,1)),
  placed_at TEXT, revision INTEGER CHECK(revision IS NULL OR revision>0), desired_state TEXT NOT NULL DEFAULT 'stopped', observed_state TEXT NOT NULL DEFAULT 'stopped', admission_enabled INTEGER NOT NULL DEFAULT 0, dispatch_enabled INTEGER NOT NULL DEFAULT 0, pending_start_until_ms INTEGER, last_error TEXT, device TEXT CHECK(device IS NULL OR length(device) BETWEEN 1 AND 128), device_set TEXT CHECK(device_set IS NULL OR length(device_set) BETWEEN 1 AND 4096), tensor_parallel INTEGER CHECK(tensor_parallel IS NULL OR tensor_parallel>=1),
  PRIMARY KEY(deployment_id,instance_index)
);
CREATE TABLE deployment_revision_instances(
  deployment_id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision>0),
  instances INTEGER NOT NULL CHECK(instances BETWEEN 1 AND 64),
  placement_json TEXT NOT NULL CHECK(json_valid(placement_json)), runtime_revision INTEGER, warm INTEGER NOT NULL DEFAULT 0 CHECK(warm IN (0,1)), activation TEXT NOT NULL DEFAULT 'on_demand' CHECK(activation IN ('on_demand','explicit')),
  PRIMARY KEY(deployment_id,revision),
  FOREIGN KEY(deployment_id,revision) REFERENCES effective_revisions(deployment_id,revision)
);
CREATE TABLE deployment_routes(
  route TEXT PRIMARY KEY,
  deployment_id TEXT NOT NULL REFERENCES deployments(id)
);
CREATE TABLE deployments(
    id TEXT PRIMARY KEY,
    name TEXT UNIQUE NOT NULL,
    kind TEXT NOT NULL,
    route_model_id TEXT,
    desired_state TEXT NOT NULL,
    admission_enabled INTEGER NOT NULL,
    suspended INTEGER NOT NULL,
    current_generation INTEGER NOT NULL,
    schema_version INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
, observed_state TEXT NOT NULL DEFAULT 'stopped', revision INTEGER NOT NULL DEFAULT 1 CHECK(revision >= 1), dispatch_enabled INTEGER NOT NULL DEFAULT 0 CHECK(dispatch_enabled IN (0,1)), admin_stopped INTEGER NOT NULL DEFAULT 0);
CREATE TABLE dispatch_closures(
  deployment_id TEXT NOT NULL,
  instance_index INTEGER NOT NULL CHECK(instance_index>=0),
  generation INTEGER NOT NULL,
  reason TEXT NOT NULL CHECK(reason IN ('switch','host_session','engine_exit')),
  PRIMARY KEY(deployment_id,instance_index,generation,reason)
);
CREATE TABLE domains(
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL, -- system | device_memory | filesystem | remote_storage
    observed_bytes INTEGER NULL,
    observed_at TEXT
);
CREATE TABLE effective_revisions(
  deployment_id TEXT NOT NULL REFERENCES deployments(id),
  revision INTEGER NOT NULL CHECK(revision>0),
  effective_json TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  PRIMARY KEY(deployment_id,revision)
);
CREATE TABLE embedded_host_publications(
  host_id TEXT PRIMARY KEY CHECK(length(host_id) BETWEEN 1 AND 128),
  profiles_json TEXT NOT NULL CHECK(json_valid(profiles_json) AND json_type(profiles_json)='array'),
  recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0)
);
CREATE TABLE embedded_host_settings(
  host_id TEXT PRIMARY KEY CHECK(length(host_id) BETWEEN 1 AND 128),
  lmcache TEXT NOT NULL CHECK(lmcache IN('auto','off')),
  retention TEXT NOT NULL CHECK(retention IN('standard','zero')),
  recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0)
);
CREATE TABLE "endpoint_leases"(
               host_id TEXT NOT NULL,
               host TEXT NOT NULL,
               port INTEGER NOT NULL CHECK(port BETWEEN 1 AND 65535),
               binding_id TEXT REFERENCES runtime_bindings(id),
               group_owner TEXT,
               PRIMARY KEY(host_id,host,port),
               CHECK((binding_id IS NULL) <> (group_owner IS NULL)));
CREATE TABLE engine_config_migrations (
 deployment_id TEXT NOT NULL, revision INTEGER NOT NULL,
 outcome TEXT NOT NULL CHECK(outcome IN ('migrated','refused')),
 legacy_fingerprint TEXT NOT NULL,
 fingerprint TEXT,
 legacy_command_fingerprint TEXT,
 legacy_effective_json TEXT NOT NULL,
 legacy_source_json TEXT,
 diagnostic TEXT NOT NULL,
 PRIMARY KEY(deployment_id,revision),
 FOREIGN KEY(deployment_id,revision) REFERENCES effective_revisions(deployment_id,revision),
 CHECK((outcome='migrated') = (fingerprint IS NOT NULL))
);
CREATE TABLE "engine_secrets"(
  binding_id TEXT NOT NULL REFERENCES runtime_bindings(id),
  role TEXT NOT NULL CHECK(role IN ('inference','admin')),
  incarnation TEXT NOT NULL,
  nonce BLOB NOT NULL CHECK(length(nonce)=24),
  ciphertext BLOB NOT NULL,
  PRIMARY KEY(binding_id, role)
);
CREATE TABLE enrolled_hosts (
 host_id TEXT PRIMARY KEY, host_name TEXT NOT NULL UNIQUE, key_digest TEXT NOT NULL,
 revoked INTEGER NOT NULL DEFAULT 0 CHECK(revoked IN (0,1))
);
CREATE TABLE event_meta(
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  incarnation TEXT NOT NULL,
  retained_after INTEGER NOT NULL CHECK(retained_after>=0)
);
INSERT INTO "event_meta" VALUES(1,'01ARZ3NDEKTSV4RRFFQ69G5FAV',0);
CREATE TABLE generation_history(
    deployment_id TEXT NOT NULL REFERENCES deployments,
    generation INTEGER NOT NULL,
    started_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    ended_at TEXT,
    outcome TEXT
);
CREATE TABLE group_members(
           deployment_id TEXT NOT NULL,
           instance_index INTEGER NOT NULL,
           generation INTEGER NOT NULL,
           rank INTEGER NOT NULL CHECK(rank>=0),
           host_id TEXT NOT NULL CHECK(length(host_id)>0),
           owner_id TEXT NOT NULL
             CHECK(owner_id='deployment:'||deployment_id||'/instance:'||instance_index||'/member:'||rank),
           state TEXT NOT NULL
             CHECK(state IN ('reserved','dispatching','launched','settled','uncertain')),
           dispatched INTEGER NOT NULL DEFAULT 0 CHECK(dispatched IN (0,1)),
           identities_json TEXT, launch_handle TEXT,
           CHECK(state!='reserved' OR (dispatched=0 AND identities_json IS NULL)),
           CHECK(state!='dispatching' OR (dispatched=1 AND identities_json IS NULL)),
           CHECK(state!='launched' OR (dispatched=1 AND identities_json IS NOT NULL)),
           CHECK(identities_json IS NULL OR dispatched=1),
           PRIMARY KEY(deployment_id,instance_index,generation,rank),
           UNIQUE(deployment_id,instance_index,generation,host_id),
           FOREIGN KEY(deployment_id,instance_index,generation)
             REFERENCES group_plans(deployment_id,instance_index,generation));
CREATE TABLE group_plans(
           deployment_id TEXT NOT NULL REFERENCES deployments(id),
           instance_index INTEGER NOT NULL CHECK(instance_index BETWEEN 0 AND 63),
           generation INTEGER NOT NULL CHECK(generation>0),
           plan_json TEXT NOT NULL,
           rendezvous_host TEXT NOT NULL CHECK(length(rendezvous_host)>0),
           rendezvous_port INTEGER NOT NULL CHECK(rendezvous_port BETWEEN 1 AND 65535),
           state TEXT NOT NULL CHECK(state IN ('active','settled')), failed_rank INTEGER
               CHECK(failed_rank IS NULL OR failed_rank>=0), canary_json TEXT, failure_code TEXT
               CHECK(failure_code IS NULL OR failure_code IN ('group_member_failed','group_wake_mismatch','group_stalled')),
           PRIMARY KEY(deployment_id,instance_index,generation));
CREATE TABLE group_port_exclusions(
           host_id TEXT NOT NULL CHECK(length(host_id)>0),
           port INTEGER NOT NULL CHECK(port BETWEEN 1 AND 65535),
           until_ms INTEGER NOT NULL,
           PRIMARY KEY(host_id,port));
CREATE TABLE host_activation_policies(
           host_id TEXT PRIMARY KEY,
           activation TEXT NOT NULL CHECK(activation='explicit'));
CREATE TABLE host_certificate_renewals (
 host_id TEXT NOT NULL REFERENCES enrolled_hosts(host_id), transaction_id TEXT NOT NULL,
 csr_digest TEXT NOT NULL, fingerprint TEXT NOT NULL REFERENCES host_certificates(fingerprint),
 PRIMARY KEY(host_id,transaction_id)
);
CREATE TABLE host_certificates (
 fingerprint TEXT PRIMARY KEY, host_id TEXT NOT NULL REFERENCES enrolled_hosts(host_id),
 certificate_pem TEXT NOT NULL, expires_unix INTEGER NOT NULL
);
CREATE TABLE "host_device_effective_revisions"(
  deployment_id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision>0),
  host_id TEXT NOT NULL,
  device TEXT NOT NULL CHECK(length(device) BETWEEN 1 AND 4096),
  effective_json TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  source_json TEXT NOT NULL CHECK(json_valid(source_json)),
  PRIMARY KEY(deployment_id,revision,host_id,device),
  FOREIGN KEY(deployment_id,revision,host_id) REFERENCES host_effective_revisions(deployment_id,revision,host_id)
);
CREATE TABLE host_drain_intent_deadlines(
  host_id TEXT NOT NULL CHECK(length(host_id)>0),
  drain_key TEXT NOT NULL CHECK(length(drain_key)>0),
  deadline_ms INTEGER NOT NULL CHECK(deadline_ms>=0),
  PRIMARY KEY(host_id,drain_key)
);
CREATE TABLE host_drain_intents(
  host_id TEXT NOT NULL CHECK(length(host_id)>0),
  drain_key TEXT NOT NULL CHECK(length(drain_key)>0),
  recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0),
  completed_at_ms INTEGER CHECK(completed_at_ms IS NULL OR completed_at_ms>=0),
  PRIMARY KEY(host_id,drain_key)
);
CREATE TABLE host_drains(
  host_id TEXT NOT NULL,
  operation_id TEXT NOT NULL REFERENCES operations(id),
  recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0),
  PRIMARY KEY(host_id,operation_id)
);
CREATE TABLE host_effective_revisions(
  deployment_id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision>0),
  host_id TEXT NOT NULL,
  outcome TEXT NOT NULL CHECK(outcome IN ('resolved','refused')),
  effective_json TEXT,
  fingerprint TEXT,
  diagnostic TEXT, source_json TEXT,
  PRIMARY KEY(deployment_id,revision,host_id),
  FOREIGN KEY(deployment_id,revision) REFERENCES effective_revisions(deployment_id,revision),
  CHECK((outcome='resolved') = (effective_json IS NOT NULL AND fingerprint IS NOT NULL))
);
CREATE TABLE host_enrollment_transactions (
 invitation_digest TEXT PRIMARY KEY REFERENCES host_invitations(digest),
 transaction_id TEXT NOT NULL UNIQUE, host_name TEXT NOT NULL, key_digest TEXT NOT NULL,
 csr_digest TEXT NOT NULL, fingerprint TEXT NOT NULL REFERENCES host_certificates(fingerprint)
);
CREATE TABLE host_invitations (
 digest TEXT PRIMARY KEY, host_name TEXT NOT NULL, expires_unix INTEGER NOT NULL
);
CREATE TABLE "host_launch_claims"(
  host_id TEXT PRIMARY KEY REFERENCES enrolled_hosts(host_id),
  mode TEXT NOT NULL CHECK(mode IN ('per_launch','per_instance')),
  recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0)
);
CREATE TABLE host_publication_migrations (
 host_id TEXT PRIMARY KEY REFERENCES enrolled_hosts(host_id),
 legacy_fingerprint TEXT NOT NULL, fingerprint TEXT NOT NULL,
 legacy_config_json TEXT NOT NULL
);
CREATE TABLE host_recovery_invitations(
  digest TEXT PRIMARY KEY REFERENCES host_invitations(digest),
  host_id TEXT NOT NULL REFERENCES enrolled_hosts(host_id)
);
CREATE TABLE host_resource_keys(
  host_id TEXT NOT NULL REFERENCES host_resource_namespaces(host_id),
  kind TEXT NOT NULL CHECK(kind IN ('domain','device')),
  local_id TEXT NOT NULL,
  ledger_key TEXT NOT NULL,
  PRIMARY KEY(host_id,kind,local_id),
  UNIQUE(kind,ledger_key)
);
CREATE TABLE host_resource_namespaces(
  host_id TEXT PRIMARY KEY,
  policy_key TEXT NOT NULL UNIQUE,
  kind TEXT NOT NULL CHECK(kind IN ('embedded','remote'))
);
CREATE TABLE host_resource_policies(
  host_id TEXT PRIMARY KEY,
  revision INTEGER NOT NULL CHECK(revision>0),
  policy_json TEXT NOT NULL
);
CREATE TABLE host_versions(
  host_id TEXT PRIMARY KEY REFERENCES enrolled_hosts(host_id),
  binary_version TEXT NOT NULL CHECK(length(binary_version)<=128),
  compatibility TEXT NOT NULL CHECK(compatibility IN ('supported','upgrade_recommended','upgrade_required','refused')),
  reason TEXT NOT NULL CHECK(length(reason)<=512),
  capabilities_json TEXT NOT NULL CHECK(json_valid(capabilities_json) AND json_type(capabilities_json)='array'),
  recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0)
);
CREATE TABLE hosts(
    id TEXT PRIMARY KEY,
    name TEXT,
    state TEXT
);
CREATE TABLE journal_entries(
    id TEXT PRIMARY KEY,
    host_id TEXT,
    operation_id TEXT,
    state TEXT,
    evidence TEXT,
    recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE TABLE launch_lmcache(
  binding_id TEXT PRIMARY KEY,
  deployment_id TEXT NOT NULL,
  instance_index INTEGER NOT NULL CHECK(instance_index>=0),
  generation INTEGER NOT NULL CHECK(generation>=0),
  revision INTEGER NOT NULL CHECK(revision>=1),
  host_id TEXT NOT NULL,
  mode TEXT NOT NULL CHECK(mode IN('auto','off','required')),
  retention_zero INTEGER NOT NULL DEFAULT 0 CHECK(retention_zero IN(0,1)),
  planned TEXT NOT NULL CHECK(planned IN('on','off')),
  planned_reason TEXT,
  planned_detail TEXT,
  rpc_port INTEGER CHECK(rpc_port BETWEEN 1 AND 65535),
  http_port INTEGER CHECK(http_port BETWEEN 1 AND 65535),
  pool_bytes INTEGER CHECK(pool_bytes>0),
  overhead_bytes INTEGER CHECK(overhead_bytes>=0),
  device_bytes INTEGER CHECK(device_bytes>=0),
  held_kv_bytes INTEGER CHECK(held_kv_bytes>=0),
  measured INTEGER NOT NULL DEFAULT 0 CHECK(measured IN(0,1)),
  state TEXT CHECK(state IN('on','off')),
  reason TEXT,
  detail TEXT,
  restart_park INTEGER NOT NULL DEFAULT 0 CHECK(restart_park IN(0,1)),
  off_event INTEGER NOT NULL DEFAULT 0 CHECK(off_event IN(0,1)),
  reported_at_ms INTEGER, held_kv_state TEXT
               CHECK(held_kv_state IN('parking','held')), observed_device_bytes INTEGER
               CHECK(observed_device_bytes>0),
  CHECK((planned='on')=(rpc_port IS NOT NULL AND http_port IS NOT NULL AND pool_bytes IS NOT NULL
        AND overhead_bytes IS NOT NULL AND device_bytes IS NOT NULL AND held_kv_bytes IS NOT NULL)),
  CHECK(planned='on' OR planned_reason IS NOT NULL),
  CHECK(rpc_port IS NULL OR rpc_port<>http_port)
);
CREATE TABLE "lifecycle_claims"(
               deployment_id TEXT NOT NULL REFERENCES deployments(id),
               operation_id TEXT NOT NULL REFERENCES lifecycle_runs(operation_id),
               revision INTEGER NOT NULL CHECK(revision>0),
               generation INTEGER NOT NULL CHECK(generation>0),
               instance_index INTEGER NOT NULL DEFAULT 0 CHECK(instance_index>=0),
               PRIMARY KEY(deployment_id,instance_index));
CREATE TABLE lifecycle_evidence(
  step_id TEXT PRIMARY KEY REFERENCES lifecycle_steps(id),
  evidence_json TEXT NOT NULL,
  committed_epoch INTEGER NOT NULL CHECK(committed_epoch>=0)
);
CREATE TABLE lifecycle_runs(
  operation_id TEXT PRIMARY KEY REFERENCES operations(id),
  deployment_id TEXT NOT NULL REFERENCES deployments(id),
  revision INTEGER NOT NULL CHECK(revision>0),
  generation INTEGER NOT NULL CHECK(generation>0),
  session_id TEXT NOT NULL,
  action TEXT NOT NULL CHECK(action IN ('activate','park','stop','prepare','reconcile')),
  state TEXT NOT NULL CHECK(state IN ('queued','running','uncertain','succeeded','failed')),
  deadline_ms INTEGER NOT NULL,
  plan_json TEXT NOT NULL
, instance_index INTEGER NOT NULL DEFAULT 0 CHECK(instance_index>=0));
CREATE TABLE lifecycle_steps(
  id TEXT PRIMARY KEY,
  operation_id TEXT NOT NULL REFERENCES lifecycle_runs(operation_id),
  ordinal INTEGER NOT NULL CHECK(ordinal>=0),
  deployment_id TEXT NOT NULL REFERENCES deployments(id),
  binding_id TEXT NOT NULL REFERENCES runtime_bindings(id),
  session_id TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('planned','armed','uncertain','completed','cancelled')),
  step_json TEXT NOT NULL,
  grant_id TEXT UNIQUE REFERENCES resource_grants(id),
  UNIQUE(operation_id,ordinal)
);
CREATE TABLE lmcache_fallbacks(
  deployment_id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision>=1),
  host_id TEXT NOT NULL,
  profile_name TEXT NOT NULL,
  profile_fingerprint TEXT NOT NULL,
  detail TEXT NOT NULL,
  recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0),
  PRIMARY KEY(deployment_id,revision,host_id,profile_name,profile_fingerprint)
);
CREATE TABLE lmcache_measurements(
  deployment_id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision>=1),
  host_id TEXT NOT NULL,
  overhead_bytes INTEGER NOT NULL CHECK(overhead_bytes>=0),
  device_bytes INTEGER NOT NULL CHECK(device_bytes>=0),
  binding_id TEXT NOT NULL,
  measured_at_ms INTEGER NOT NULL CHECK(measured_at_ms>=0),
  PRIMARY KEY(deployment_id,revision,host_id)
);
CREATE TABLE lmcache_relaunches(
  deployment_id TEXT NOT NULL,
  instance_index INTEGER NOT NULL CHECK(instance_index>=0),
  generation INTEGER NOT NULL CHECK(generation>=0),
  reason TEXT NOT NULL CHECK(reason IN('host_off','retention_zero')),
  stop_operation_id TEXT NOT NULL,
  PRIMARY KEY(deployment_id,instance_index)
);
CREATE TABLE managed_configuration_sources (
 deployment_id TEXT NOT NULL, revision INTEGER NOT NULL, config_json TEXT NOT NULL,
 PRIMARY KEY(deployment_id,revision),
 FOREIGN KEY(deployment_id,revision) REFERENCES effective_revisions(deployment_id,revision)
);
CREATE TABLE management_events(
  sequence INTEGER PRIMARY KEY AUTOINCREMENT,
  recorded_at_ms INTEGER NOT NULL,
  kind TEXT NOT NULL,
  deployment_id TEXT,
  operation_id TEXT,
  payload_json TEXT NOT NULL
);
CREATE TABLE "model_sources"(
  deployment_id TEXT NOT NULL CHECK(length(deployment_id)>0),
  revision INTEGER NOT NULL CHECK(revision>0),
  host_id TEXT NOT NULL CHECK(length(host_id)>0),
  source_key TEXT NOT NULL CHECK(source_key LIKE 'sources/%'),
  state TEXT NOT NULL CHECK(state IN ('pending','downloading','verified','failed')),
  bytes_done INTEGER NOT NULL CHECK(bytes_done>=0),
  bytes_total INTEGER NOT NULL CHECK(bytes_total>=0),
  reason TEXT CHECK((state='failed')=(reason IS NOT NULL)),
  terminal INTEGER NOT NULL CHECK(terminal IN (0,1)),
  updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms>=0),
  PRIMARY KEY(deployment_id,revision,host_id,source_key)
);
CREATE TABLE operations(
    id TEXT PRIMARY KEY,
    deployment_id TEXT REFERENCES deployments,
    kind TEXT NOT NULL,
    state TEXT NOT NULL,
    error_code TEXT,
    idempotency_key TEXT UNIQUE,
    accepted_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE TABLE owned_launch_associations(
  step_id TEXT PRIMARY KEY REFERENCES lifecycle_steps(id),
  binding_id TEXT NOT NULL UNIQUE REFERENCES runtime_bindings(id),
  incarnation TEXT NOT NULL UNIQUE,
  association_json TEXT NOT NULL CHECK(length(CAST(association_json AS BLOB)) <= 1048576)
);
CREATE TABLE owners(
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    deployment_id TEXT NULL REFERENCES deployments
);
CREATE TABLE parked_launch_residues(
  deployment_id TEXT NOT NULL,
  instance_index INTEGER NOT NULL CHECK(instance_index>=0),
  generation INTEGER NOT NULL,
  domain TEXT NOT NULL,
  first_bytes INTEGER NOT NULL CHECK(first_bytes>0),
  first_step_id TEXT NOT NULL,
  last_bytes INTEGER NOT NULL CHECK(last_bytes>0),
  last_step_id TEXT NOT NULL,
  parks INTEGER NOT NULL CHECK(parks>=1),
  measured_at_ms INTEGER NOT NULL CHECK(measured_at_ms>=0),
  stop_operation_id TEXT,
  PRIMARY KEY(deployment_id,instance_index,generation,domain)
);
CREATE TABLE "parked_measurements"(
  deployment_id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision>=1),
  host_id TEXT NOT NULL,
  installation TEXT NOT NULL,
  tensor_parallel INTEGER NOT NULL DEFAULT 1 CHECK(tensor_parallel>=1),
  domain TEXT NOT NULL,
  bytes INTEGER NOT NULL CHECK(bytes>0),
  step_id TEXT NOT NULL,
  measured_at_ms INTEGER NOT NULL CHECK(measured_at_ms>=0),
  PRIMARY KEY(deployment_id,revision,host_id,installation,tensor_parallel,domain)
);
CREATE TABLE profile_retirement_stops(
  host_id TEXT NOT NULL,
  profile TEXT NOT NULL,
  operation_id TEXT NOT NULL REFERENCES operations(id),
  PRIMARY KEY(host_id, profile, operation_id),
  FOREIGN KEY(host_id, profile) REFERENCES profile_retirements(host_id, profile) ON DELETE CASCADE
);
CREATE TABLE profile_retirements(
  host_id TEXT NOT NULL CHECK(length(host_id) BETWEEN 1 AND 128),
  profile TEXT NOT NULL CHECK(length(profile) BETWEEN 1 AND 64),
  retire_key TEXT NOT NULL CHECK(length(retire_key) BETWEEN 1 AND 128),
  state TEXT NOT NULL CHECK(state IN ('retiring','confirmed')),
  recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0),
  deadline_ms INTEGER NOT NULL CHECK(deadline_ms>=recorded_at_ms),
  PRIMARY KEY(host_id, profile)
);
CREATE TABLE remote_binding_ingress (
 binding_id TEXT PRIMARY KEY REFERENCES runtime_bindings(id),
 host_id TEXT NOT NULL REFERENCES enrolled_hosts(host_id), endpoint TEXT NOT NULL
);
CREATE TABLE request_lease_cancellations(
  lease_id TEXT PRIMARY KEY REFERENCES request_leases(id) ON DELETE CASCADE,
  cancelled_at_ms INTEGER NOT NULL CHECK(cancelled_at_ms>=0)
, engine_answered INTEGER NOT NULL DEFAULT 0 CHECK(engine_answered IN (0,1)));
CREATE TABLE request_leases(
    id TEXT PRIMARY KEY,
    deployment_id TEXT NOT NULL REFERENCES deployments(id),
    revision INTEGER NOT NULL CHECK(revision>=1),
    generation INTEGER NOT NULL CHECK(generation>=1),
    session_id TEXT NOT NULL,
    disposition TEXT NOT NULL CHECK(disposition IN ('inflight','uncertain'))
, instance_index INTEGER NOT NULL DEFAULT 0 CHECK(instance_index>=0));
CREATE TABLE reservations(
    owner_id TEXT NOT NULL REFERENCES owners,
    domain_id TEXT,
    bytes INTEGER NOT NULL,
    phase TEXT NOT NULL,
    exclusive_devices TEXT -- JSON array
);
CREATE TABLE resource_grants(
    id TEXT PRIMARY KEY,
    deployment_id TEXT NOT NULL REFERENCES deployments(id),
    operation_id TEXT NOT NULL REFERENCES operations(id),
    request_json TEXT NOT NULL,
    committed_epoch INTEGER NOT NULL UNIQUE CHECK(committed_epoch > 0)
);
CREATE TABLE resource_ledger_meta(
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    epoch INTEGER NOT NULL CHECK(epoch >= 0)
);
INSERT INTO "resource_ledger_meta" VALUES(1,0);
CREATE TABLE "resource_owners"(
               owner_id TEXT PRIMARY KEY,
               footprint_json TEXT NOT NULL,
               deployment_id TEXT NOT NULL REFERENCES deployments(id),
               instance_index INTEGER NOT NULL DEFAULT 0 CHECK(instance_index>=0),
               member_rank INTEGER CHECK(member_rank IS NULL OR member_rank>=0),
               CHECK((member_rank IS NULL
                      AND ((instance_index=0 AND owner_id=deployment_id)
                        OR (instance_index>0 AND owner_id='deployment:'||deployment_id||'/instance:'||instance_index)))
                  OR (member_rank IS NOT NULL
                      AND owner_id='deployment:'||deployment_id||'/instance:'||instance_index||'/member:'||member_rank)));
CREATE TABLE revoked_host_certificates(
  fingerprint TEXT PRIMARY KEY REFERENCES host_certificates(fingerprint),
  revoked_at_unix INTEGER NOT NULL CHECK(revoked_at_unix>=0)
);
CREATE TABLE runtime_bindings(
  id TEXT PRIMARY KEY,
  deployment_id TEXT NOT NULL REFERENCES deployments(id),
  revision INTEGER NOT NULL CHECK(revision>0),
  incarnation TEXT NOT NULL UNIQUE,
  ownership TEXT NOT NULL CHECK(ownership IN ('managed','attached')),
  binding_json TEXT NOT NULL,
  identities_json TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('reserved','live','uncertain','released'))
, instance_index INTEGER NOT NULL DEFAULT 0 CHECK(instance_index>=0));
CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY);
INSERT INTO "schema_migrations" VALUES(1);
INSERT INTO "schema_migrations" VALUES(2);
INSERT INTO "schema_migrations" VALUES(3);
INSERT INTO "schema_migrations" VALUES(4);
INSERT INTO "schema_migrations" VALUES(5);
INSERT INTO "schema_migrations" VALUES(6);
INSERT INTO "schema_migrations" VALUES(7);
INSERT INTO "schema_migrations" VALUES(8);
INSERT INTO "schema_migrations" VALUES(9);
INSERT INTO "schema_migrations" VALUES(10);
INSERT INTO "schema_migrations" VALUES(11);
INSERT INTO "schema_migrations" VALUES(12);
INSERT INTO "schema_migrations" VALUES(13);
INSERT INTO "schema_migrations" VALUES(14);
INSERT INTO "schema_migrations" VALUES(15);
INSERT INTO "schema_migrations" VALUES(16);
INSERT INTO "schema_migrations" VALUES(17);
INSERT INTO "schema_migrations" VALUES(18);
INSERT INTO "schema_migrations" VALUES(19);
INSERT INTO "schema_migrations" VALUES(20);
INSERT INTO "schema_migrations" VALUES(21);
INSERT INTO "schema_migrations" VALUES(22);
INSERT INTO "schema_migrations" VALUES(23);
INSERT INTO "schema_migrations" VALUES(24);
INSERT INTO "schema_migrations" VALUES(25);
INSERT INTO "schema_migrations" VALUES(26);
INSERT INTO "schema_migrations" VALUES(27);
INSERT INTO "schema_migrations" VALUES(28);
INSERT INTO "schema_migrations" VALUES(29);
INSERT INTO "schema_migrations" VALUES(30);
INSERT INTO "schema_migrations" VALUES(31);
INSERT INTO "schema_migrations" VALUES(32);
INSERT INTO "schema_migrations" VALUES(33);
INSERT INTO "schema_migrations" VALUES(34);
INSERT INTO "schema_migrations" VALUES(35);
INSERT INTO "schema_migrations" VALUES(36);
INSERT INTO "schema_migrations" VALUES(37);
INSERT INTO "schema_migrations" VALUES(38);
INSERT INTO "schema_migrations" VALUES(39);
INSERT INTO "schema_migrations" VALUES(40);
INSERT INTO "schema_migrations" VALUES(41);
INSERT INTO "schema_migrations" VALUES(42);
INSERT INTO "schema_migrations" VALUES(43);
INSERT INTO "schema_migrations" VALUES(44);
INSERT INTO "schema_migrations" VALUES(45);
INSERT INTO "schema_migrations" VALUES(46);
INSERT INTO "schema_migrations" VALUES(47);
INSERT INTO "schema_migrations" VALUES(48);
INSERT INTO "schema_migrations" VALUES(49);
INSERT INTO "schema_migrations" VALUES(50);
INSERT INTO "schema_migrations" VALUES(51);
INSERT INTO "schema_migrations" VALUES(52);
INSERT INTO "schema_migrations" VALUES(53);
INSERT INTO "schema_migrations" VALUES(54);
INSERT INTO "schema_migrations" VALUES(55);
INSERT INTO "schema_migrations" VALUES(56);
INSERT INTO "schema_migrations" VALUES(57);
INSERT INTO "schema_migrations" VALUES(58);
CREATE TABLE "startup_measurements"(
  deployment_id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK(revision>=1),
  host_id TEXT NOT NULL,
  installation TEXT NOT NULL,
  tensor_parallel INTEGER NOT NULL DEFAULT 1 CHECK(tensor_parallel>=1),
  domain TEXT NOT NULL CHECK(domain<>''),
  peak_bytes INTEGER NOT NULL CHECK(peak_bytes>0),
  step_id TEXT NOT NULL,
  measured_at_ms INTEGER NOT NULL CHECK(measured_at_ms>=0),
  PRIMARY KEY(deployment_id,revision,host_id,installation,tensor_parallel,domain)
);
CREATE TABLE "wake_canaries"(
  deployment_id TEXT NOT NULL,
  instance_index INTEGER NOT NULL CHECK(instance_index>=0),
  generation INTEGER NOT NULL,
  incarnation TEXT NOT NULL,
  prompt TEXT NOT NULL,
  tokens_json TEXT NOT NULL,
  text TEXT NOT NULL,
  recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0),
  mismatch_operation_id TEXT,
  kind TEXT NOT NULL CHECK(kind IN ('completion','decision')),
  probe_version INTEGER NOT NULL CHECK(probe_version>=1),
  decision_json TEXT,
  tolerance REAL,
  CHECK((kind='completion' AND decision_json IS NULL AND tolerance IS NULL AND (tokens_json<>'[]' OR text<>''))
     OR (kind='decision' AND decision_json IS NOT NULL AND tolerance IS NOT NULL AND tokens_json='[]' AND text='')),
  PRIMARY KEY(deployment_id,instance_index,generation)
);
CREATE INDEX request_leases_deployment ON request_leases(deployment_id);
CREATE UNIQUE INDEX one_embedded_resource_namespace ON host_resource_namespaces(kind) WHERE kind='embedded';
CREATE UNIQUE INDEX one_retained_binding ON runtime_bindings(deployment_id,instance_index)
           WHERE state!='released';
CREATE UNIQUE INDEX one_activation ON lifecycle_runs(deployment_id,instance_index,revision,generation)
           WHERE action='activate' AND state IN ('queued','running','uncertain');
CREATE VIEW instance_runtime AS
           SELECT d.id AS id, i.instance_index AS instance_index,
                  CASE WHEN d.revision=i.revision OR EXISTS(SELECT 1 FROM effective_revisions e WHERE e.deployment_id=d.id AND e.revision=d.revision)
                       THEN i.revision END AS revision,
                  i.generation AS current_generation, d.kind AS kind, d.name AS name,
                  d.route_model_id AS route_model_id, i.desired_state AS desired_state,
                  i.observed_state AS observed_state, i.admission_enabled AS admission_enabled,
                  i.dispatch_enabled AS dispatch_enabled, d.suspended AS suspended,
                  d.revision AS deployment_revision, i.host_id AS host_id, i.state AS lifecycle
             FROM deployments d JOIN deployment_instances i ON i.deployment_id=d.id;
CREATE TRIGGER deployment_instance_zero AFTER INSERT ON deployments
         BEGIN
           INSERT OR IGNORE INTO deployment_instances(deployment_id,instance_index,revision,generation,desired_state,observed_state,admission_enabled,dispatch_enabled)
             VALUES(NEW.id,0,NEW.revision,NEW.current_generation,NEW.desired_state,NEW.observed_state,NEW.admission_enabled,NEW.dispatch_enabled);
         END;
CREATE TRIGGER legacy_deployment_mirror
           AFTER UPDATE OF revision,current_generation,desired_state,observed_state,admission_enabled,dispatch_enabled ON deployments
           WHEN NOT EXISTS(SELECT 1 FROM deployment_revision_instances r WHERE r.deployment_id=NEW.id)
         BEGIN
           UPDATE deployment_instances SET revision=NEW.revision,generation=NEW.current_generation,
                  desired_state=NEW.desired_state,observed_state=NEW.observed_state,
                  admission_enabled=NEW.admission_enabled,dispatch_enabled=NEW.dispatch_enabled
            WHERE deployment_id=NEW.id AND instance_index=0;
         END;
CREATE TRIGGER legacy_instance_mirror
           AFTER UPDATE OF revision,generation,desired_state,observed_state,admission_enabled,dispatch_enabled ON deployment_instances
           WHEN NEW.instance_index=0 AND NOT EXISTS(SELECT 1 FROM deployment_revision_instances r WHERE r.deployment_id=NEW.deployment_id)
         BEGIN
           UPDATE deployments SET revision=COALESCE(NEW.revision,revision),
                  current_generation=MAX(current_generation,COALESCE(NEW.generation,0)),
                  desired_state=NEW.desired_state,observed_state=NEW.observed_state,
                  admission_enabled=NEW.admission_enabled,dispatch_enabled=NEW.dispatch_enabled
            WHERE id=NEW.deployment_id;
         END;
CREATE TRIGGER instance_aggregate_insert AFTER INSERT ON deployment_instances
             WHEN EXISTS(SELECT 1 FROM deployment_revision_instances r WHERE r.deployment_id=NEW.deployment_id)
             BEGIN UPDATE deployments SET
       desired_state=CASE WHEN EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.desired_state='ready') THEN 'ready' ELSE 'stopped' END,
       observed_state=CASE WHEN EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.observed_state='ready') THEN 'ready'
                           WHEN EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.observed_state='parked') THEN 'parked'
                           ELSE 'stopped' END,
       admission_enabled=EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.admission_enabled=1),
       dispatch_enabled=EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.dispatch_enabled=1) WHERE id=NEW.deployment_id; END;
CREATE TRIGGER instance_aggregate_update AFTER UPDATE OF desired_state,observed_state,admission_enabled,dispatch_enabled ON deployment_instances
             WHEN EXISTS(SELECT 1 FROM deployment_revision_instances r WHERE r.deployment_id=NEW.deployment_id)
             BEGIN UPDATE deployments SET
       desired_state=CASE WHEN EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.desired_state='ready') THEN 'ready' ELSE 'stopped' END,
       observed_state=CASE WHEN EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.observed_state='ready') THEN 'ready'
                           WHEN EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.observed_state='parked') THEN 'parked'
                           ELSE 'stopped' END,
       admission_enabled=EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.admission_enabled=1),
       dispatch_enabled=EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.dispatch_enabled=1) WHERE id=NEW.deployment_id; END;
CREATE TRIGGER instance_aggregate_delete AFTER DELETE ON deployment_instances
             WHEN EXISTS(SELECT 1 FROM deployment_revision_instances r WHERE r.deployment_id=OLD.deployment_id)
             BEGIN UPDATE deployments SET
       desired_state=CASE WHEN EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.desired_state='ready') THEN 'ready' ELSE 'stopped' END,
       observed_state=CASE WHEN EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.observed_state='ready') THEN 'ready'
                           WHEN EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.observed_state='parked') THEN 'parked'
                           ELSE 'stopped' END,
       admission_enabled=EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.admission_enabled=1),
       dispatch_enabled=EXISTS(SELECT 1 FROM deployment_instances a WHERE a.deployment_id=deployments.id AND a.dispatch_enabled=1) WHERE id=OLD.deployment_id; END;
CREATE UNIQUE INDEX one_instance_owner
               ON resource_owners(deployment_id,instance_index) WHERE member_rank IS NULL;
CREATE INDEX endpoint_leases_binding ON endpoint_leases(binding_id);
CREATE INDEX endpoint_leases_group ON endpoint_leases(group_owner)
               WHERE group_owner IS NOT NULL;
CREATE UNIQUE INDEX one_unsettled_group_plan
           ON group_plans(deployment_id,instance_index) WHERE state!='settled';
CREATE UNIQUE INDEX one_held_rendezvous_port
           ON group_plans(rendezvous_host,rendezvous_port) WHERE state!='settled';
CREATE INDEX lifecycle_steps_binding ON lifecycle_steps(binding_id);
CREATE INDEX journal_entries_operation ON journal_entries(operation_id);
CREATE INDEX launch_lmcache_host ON launch_lmcache(host_id);
CREATE INDEX launch_lmcache_instance ON launch_lmcache(deployment_id,instance_index);
DELETE FROM "sqlite_sequence";
COMMIT;
