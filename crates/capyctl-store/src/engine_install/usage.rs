//! ADR 0044 §5: one coherent view for inspection and uninstall fencing.
use super::*;

pub(super) fn read(
    tx: &Transaction<'_>,
    host_id: &str,
    install_id: &str,
    directory: &Path,
) -> Result<EngineInstallUsage> {
    let mut usage = EngineInstallUsage::default();
    let documents: Vec<String> = tx.prepare("SELECT config_json FROM raw_host_publications WHERE host_id=?1 UNION ALL SELECT config_json FROM approved_host_publications WHERE host_id=?1 UNION ALL SELECT profiles_json FROM engine_install_profiles WHERE host_id=?1")?
        .query_map([host_id], |r| r.get(0))?.collect::<std::result::Result<_,_>>()?;
    for body in documents {
        let value: Value = serde_json::from_str(&body)?;
        let profiles = value.get("runtime_profiles").unwrap_or(&value);
        let profiles = profiles
            .as_object()
            .ok_or(EngineInstallStoreError::Invalid)?;
        for (name, profile) in profiles {
            if matches_profile(profile, install_id, directory) {
                usage.registered_profiles.push(name.clone());
            }
        }
    }
    let bindings: Vec<(String,String,String,String,String)> = tx.prepare(
        "SELECT b.id,b.state,b.identities_json,b.binding_json,COALESCE(h.effective_json,e.effective_json)
         FROM runtime_bindings b JOIN effective_revisions e ON e.deployment_id=b.deployment_id AND e.revision=b.revision
         LEFT JOIN host_effective_revisions h ON h.deployment_id=b.deployment_id AND h.revision=b.revision AND h.host_id=?1
         LEFT JOIN deployment_instances i ON i.deployment_id=b.deployment_id AND i.instance_index=b.instance_index
         WHERE b.state!='released' AND (i.host_id=?1
           OR (i.host_id IS NULL AND (h.host_id=?1 OR json_extract(e.effective_json,'$.host.name')=?1))
           OR EXISTS(SELECT 1 FROM remote_binding_ingress ingress WHERE ingress.binding_id=b.id AND ingress.host_id=?1))")?
        .query_map([host_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?.collect::<std::result::Result<_,_>>()?;
    for (id, state, identities, binding, body) in bindings {
        let effective: Value = serde_json::from_str(&body)?;
        let binding: Value = serde_json::from_str(&binding)?;
        if matches_profile(&effective["profile"], install_id, directory)
            || value_uses_directory(&binding, directory)
        {
            usage.retained_bindings.push(id.clone());
            let identities: Value = serde_json::from_str(&identities)?;
            if state != "reserved" || identities.as_array().is_none_or(|a| !a.is_empty()) {
                usage
                    .running_processes
                    .push(format!("binding:{id}:{state}"));
            }
        }
    }
    let members: Vec<(String,u32,u32,String,String,Option<String>)> = tx.prepare(
        "SELECT m.deployment_id,m.instance_index,m.rank,m.state,p.plan_json,COALESCE(h.effective_json,e.effective_json)
         FROM group_members m JOIN group_plans p USING(deployment_id,instance_index,generation)
         LEFT JOIN deployment_instances i ON i.deployment_id=m.deployment_id AND i.instance_index=m.instance_index AND i.generation=m.generation
         LEFT JOIN effective_revisions e ON e.deployment_id=m.deployment_id AND e.revision=i.revision
         LEFT JOIN host_effective_revisions h ON h.deployment_id=m.deployment_id AND h.revision=i.revision AND h.host_id=m.host_id
         WHERE m.host_id=?1 AND m.state!='settled'")?
        .query_map([host_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)))?.collect::<std::result::Result<_,_>>()?;
    for (deployment, instance, rank, state, body, effective) in members {
        let plan: Value = serde_json::from_str(&body)?;
        let effective: Option<Value> = effective
            .map(|body| serde_json::from_str(&body))
            .transpose()?;
        // Unknown frozen ownership is a blocker, not proof that an engine is idle.
        if effective
            .as_ref()
            .is_none_or(|e| matches_profile(&e["profile"], install_id, directory))
            || value_uses_directory(&plan, directory)
        {
            let id = format!("group:{deployment}:{instance}:{rank}");
            usage.retained_bindings.push(id.clone());
            if state != "reserved" {
                usage.running_processes.push(format!("{id}:{state}"));
            }
        }
    }
    usage.registered_profiles.sort();
    usage.registered_profiles.dedup();
    usage.running_processes.sort();
    usage.running_processes.dedup();
    usage.retained_bindings.sort();
    usage.retained_bindings.dedup();
    Ok(usage)
}
