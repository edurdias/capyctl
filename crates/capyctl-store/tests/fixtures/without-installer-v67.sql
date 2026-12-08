-- T58 T61 T62: restore the pre-installer schema, not merely the migration stamps.
-- Preserve all deployment and member owners while undoing migrations 70, 69,
-- 68 and 67. Migration 70 (#332) added a column to two tables; drop it so the
-- migration can add it again.
ALTER TABLE checkpoint_digests DROP COLUMN excluded_weight_files_json;
ALTER TABLE checkpoint_sizes DROP COLUMN excluded_weight_files_json;
DROP TABLE inference_default_import;
DROP TABLE inference_keys;
DROP TABLE desktop_grants;
CREATE TABLE resource_owners_before_v67(
  owner_id TEXT PRIMARY KEY,
  footprint_json TEXT NOT NULL,
  deployment_id TEXT NOT NULL REFERENCES deployments(id),
  instance_index INTEGER NOT NULL DEFAULT 0 CHECK(instance_index>=0),
  member_rank INTEGER CHECK(member_rank IS NULL OR member_rank>=0),
  CHECK((member_rank IS NULL
      AND ((instance_index=0 AND owner_id=deployment_id)
        OR (instance_index>0 AND owner_id='deployment:'||deployment_id||'/instance:'||instance_index)))
    OR (member_rank IS NOT NULL
      AND owner_id='deployment:'||deployment_id||'/instance:'||instance_index||'/member:'||member_rank))
);
INSERT INTO resource_owners_before_v67(owner_id,footprint_json,deployment_id,instance_index,member_rank)
  SELECT owner_id,footprint_json,deployment_id,instance_index,member_rank FROM resource_owners;
DROP TABLE resource_owners;
ALTER TABLE resource_owners_before_v67 RENAME TO resource_owners;
CREATE UNIQUE INDEX one_instance_owner ON resource_owners(deployment_id,instance_index)
  WHERE member_rank IS NULL;
DROP TABLE engine_install_charges;
DROP TABLE engine_install_observations;
DROP TABLE engine_install_disk_observations;
DROP TABLE engine_install_profiles;
DROP TABLE engine_install_uninstall_claims;
