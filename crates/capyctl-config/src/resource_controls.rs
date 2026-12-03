use crate::effective::{DomainPolicy, HostPolicy, PortRange, QueuePolicy, Sharing};
use crate::parked_growth::{ParkedGrowthLimit, MAX_PERCENT};
use crate::{ConfigError, ConfigErrorCode};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResourceControls {
    pub domains: BTreeMap<String, DomainPolicy>,
    pub max_parked: u32,
    pub observation_ttl_ms: i64,
    pub planner_max_states: u32,
    pub queue: QueuePolicy,
    pub device_sharing: Sharing,
    pub device_sharing_overrides: BTreeMap<String, Sharing>,
    /// ADR 0014 amendment A19: the bound on one launch's parked-charge
    /// growth before its next park is a stop. Encoded only when stated.
    #[serde(skip_serializing_if = "ParkedGrowthLimit::is_auto")]
    pub parked_growth_limit: ParkedGrowthLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResourceContext {
    pub host_id: String,
    pub domain_ids: BTreeSet<String>,
    pub device_domains: BTreeMap<String, String>,
    pub endpoint_port_range: PortRange,
}

fn invalid(detail: &'static str) -> ConfigError {
    ConfigError::new(
        ConfigErrorCode::UnsupportedCombination,
        "resource_policy",
        detail,
    )
}

fn bound_error(
    path: impl Into<String>,
    value: impl std::fmt::Display,
    allowed: impl std::fmt::Display,
) -> ConfigError {
    ConfigError::new(
        ConfigErrorCode::InvalidValue,
        path,
        format!("given {value}; allowed range: {allowed}"),
    )
}

fn combination_bound_error(
    path: impl Into<String>,
    value: impl std::fmt::Display,
    allowed: impl std::fmt::Display,
) -> ConfigError {
    let mut error = bound_error(path, value, allowed);
    error.code = ConfigErrorCode::UnsupportedCombination;
    error
}

fn check_bound(path: &str, value: i64, min: i64, max: i64, unit: &str) -> Result<(), ConfigError> {
    if !(min..=max).contains(&value) {
        return Err(bound_error(
            path,
            format_args!("{value}{unit}"),
            format_args!("{min} to {max}{unit}"),
        ));
    }
    Ok(())
}

impl ResourceControls {
    pub fn from_host(host: &HostPolicy) -> Self {
        Self {
            domains: host.domains.clone(),
            max_parked: host.max_parked,
            observation_ttl_ms: host.observation_ttl_ms,
            planner_max_states: host.planner_max_states,
            queue: host.queue.clone(),
            device_sharing: host.device_sharing,
            device_sharing_overrides: host
                .devices
                .iter()
                .map(|(id, policy)| (id.clone(), policy.sharing))
                .collect(),
            parked_growth_limit: host.parked_growth_limit,
        }
    }

    pub fn validate(&self, context: &ResourceContext) -> Result<(), ConfigError> {
        if context.host_id.is_empty()
            || context.domain_ids.is_empty()
            || context.domain_ids.iter().any(String::is_empty)
            || context.device_domains.iter().any(|(device, domain)| {
                device.is_empty() || domain.is_empty() || !context.domain_ids.contains(domain)
            })
        {
            return Err(invalid("invalid immutable resource context"));
        }
        check_bound(
            "resource_policy.endpoint_port_range.start",
            i64::from(context.endpoint_port_range.start),
            1,
            i64::from(u16::MAX),
            "",
        )?;
        if context.endpoint_port_range.start > context.endpoint_port_range.end {
            return Err(combination_bound_error(
                "resource_policy.endpoint_port_range.end",
                context.endpoint_port_range.end,
                format_args!(
                    "{} to {} (resource_policy.endpoint_port_range.start = {})",
                    context.endpoint_port_range.start,
                    u16::MAX,
                    context.endpoint_port_range.start,
                ),
            ));
        }
        if self.domains.keys().collect::<BTreeSet<_>>()
            != context.domain_ids.iter().collect::<BTreeSet<_>>()
            || self
                .device_sharing_overrides
                .keys()
                .collect::<BTreeSet<_>>()
                != context.device_domains.keys().collect::<BTreeSet<_>>()
        {
            return Err(invalid("resource controls do not match immutable context"));
        }
        for (id, domain) in &self.domains {
            let id = capyctl_domain::resources::local_domain(id);
            if domain.managed_limit <= 0 {
                return Err(bound_error(
                    format!("resource_policy.domains.{id}.managed_limit"),
                    format_args!("{} bytes", domain.managed_limit),
                    format_args!("1 to {} bytes", i64::MAX),
                ));
            }
            if domain.free_reserve < 0 {
                return Err(bound_error(
                    format!("resource_policy.domains.{id}.free_reserve"),
                    format_args!("{} bytes", domain.free_reserve),
                    format_args!("0 to {} bytes", i64::MAX),
                ));
            }
            if let Some(value) = domain.host_kv_limit.filter(|value| *value < 0) {
                return Err(bound_error(
                    format!("resource_policy.domains.{id}.host_kv_limit"),
                    format_args!("{value} bytes"),
                    format_args!("0 to {} bytes", i64::MAX),
                ));
            }
            if let Some(value) = domain.parked_limit.filter(|value| *value < 0) {
                return Err(bound_error(
                    format!("resource_policy.domains.{id}.parked_limit"),
                    format_args!("{value} bytes"),
                    format_args!("0 to {} bytes", i64::MAX),
                ));
            }
        }
        if self.device_sharing == Sharing::Exclusive {
            if let Some((id, _)) = self
                .device_sharing_overrides
                .iter()
                .find(|(_, sharing)| **sharing == Sharing::Shared)
            {
                let id = id
                    .strip_prefix("host/")
                    .and_then(|key| key.rsplit_once("/device/"))
                    .map_or(id.as_str(), |(_, local)| local);
                return Err(ConfigError::new(
                    ConfigErrorCode::UnsupportedCombination,
                    format!("resource_policy.devices.{id}.sharing"),
                    "given shared; allowed exclusive when resource_policy.device_sharing is exclusive",
                ));
            }
        }
        check_bound(
            "resource_policy.max_parked",
            i64::from(self.max_parked),
            0,
            16,
            "",
        )?;
        check_bound(
            "resource_policy.observation_ttl",
            self.observation_ttl_ms,
            1,
            10_000,
            " ms",
        )?;
        check_bound(
            "resource_policy.planner_max_states",
            i64::from(self.planner_max_states),
            1,
            65_536,
            "",
        )?;
        // SPEC §10 (owner decision 2026-10-08): 0 lets no request wait for
        // a deployment; one beyond its in-flight bound is refused at once.
        check_bound(
            "resource_policy.queue.max_pending_per_deployment",
            i64::from(self.queue.max_pending_per_deployment),
            0,
            4_096,
            "",
        )?;
        check_bound(
            "resource_policy.queue.max_pending_total",
            i64::from(self.queue.max_pending_total),
            1,
            16_384,
            "",
        )?;
        if self.queue.max_pending_per_deployment > self.queue.max_pending_total {
            return Err(combination_bound_error(
                "resource_policy.queue.max_pending_per_deployment",
                self.queue.max_pending_per_deployment,
                format_args!(
                    "0 to {} (resource_policy.queue.max_pending_total = {})",
                    self.queue.max_pending_total, self.queue.max_pending_total,
                ),
            ));
        }
        // ADR 0036 §10: a host's aggregate body budget must not exceed
        // the historical 64 × 8 MiB ingress exposure.
        check_bound(
            "resource_policy.queue.max_buffered_bytes_total",
            self.queue.max_buffered_bytes_total,
            1,
            crate::inference_limits::MAX_BODY_BYTES as i64,
            " bytes",
        )?;
        check_bound(
            "resource_policy.queue.request_deadline",
            self.queue.request_deadline_ms,
            1,
            3_600_000,
            " ms",
        )?;
        check_bound(
            "resource_policy.queue.admission_window",
            self.queue.admission_window_ms,
            1,
            30_000,
            " ms",
        )?;
        if self.queue.admission_window_ms > self.queue.request_deadline_ms {
            return Err(combination_bound_error(
                "resource_policy.queue.admission_window",
                format_args!("{} ms", self.queue.admission_window_ms),
                format_args!(
                    "1 to {} ms (resource_policy.queue.request_deadline = {} ms)",
                    self.queue.request_deadline_ms, self.queue.request_deadline_ms,
                ),
            ));
        }
        check_bound(
            "resource_policy.queue.stream_idle_timeout",
            self.queue.stream_idle_ms,
            1_000,
            3_600_000,
            " ms",
        )?;
        match self.parked_growth_limit {
            ParkedGrowthLimit::Percent(percent) if percent > MAX_PERCENT => {
                return Err(bound_error(
                    "resource_policy.parked_growth_limit",
                    format_args!("{percent}%"),
                    format_args!("0% to {MAX_PERCENT}%"),
                ));
            }
            ParkedGrowthLimit::Bytes(bytes) if bytes < 0 => {
                return Err(bound_error(
                    "resource_policy.parked_growth_limit",
                    format_args!("{bytes} bytes"),
                    format_args!("0 to {} bytes", i64::MAX),
                ));
            }
            _ => {}
        }
        Ok(())
    }
}

impl ResourceContext {
    pub fn from_host(host: &HostPolicy) -> Self {
        Self {
            host_id: host.name.clone(),
            domain_ids: host.domains.keys().cloned().collect(),
            device_domains: host
                .devices
                .iter()
                .map(|(id, policy)| (id.clone(), policy.domain.clone()))
                .collect(),
            endpoint_port_range: host.endpoint_port_range.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effective::{
        DevicePolicy, DomainMemory, DomainPolicy, PortRange, QueuePolicy, Sharing,
    };
    use std::collections::{BTreeMap, BTreeSet};

    fn host() -> crate::effective::HostPolicy {
        let (context, controls) = fixture();
        crate::effective::HostPolicy {
            name: context.host_id,
            hardware_fingerprint: "hardware-secret-owner".into(),
            environment_fingerprint: "environment-secret-owner".into(),
            device_inventory_digest: None,
            model_store: "/srv/models".into(),
            domains: controls.domains,
            devices: BTreeMap::from([(
                "gpu0".into(),
                DevicePolicy {
                    domain: "system".into(),
                    sharing: Sharing::Exclusive,
                    physical_gpu_uuid: None,
                    product_name: None,
                },
            )]),
            max_parked: controls.max_parked,
            observation_ttl_ms: controls.observation_ttl_ms,
            device_sharing: controls.device_sharing,
            endpoint_port_range: context.endpoint_port_range,
            planner_max_states: controls.planner_max_states,
            queue: controls.queue,
            model_sources: Default::default(),
            parked_growth_limit: controls.parked_growth_limit,
            lmcache: Default::default(),
            retention: Default::default(),
        }
    }

    fn fixture() -> (ResourceContext, ResourceControls) {
        let context = ResourceContext {
            host_id: "host-a".into(),
            domain_ids: BTreeSet::from(["system".into()]),
            device_domains: BTreeMap::from([("gpu0".into(), "system".into())]),
            endpoint_port_range: PortRange {
                start: 20_000,
                end: 20_100,
            },
        };
        let controls = ResourceControls {
            domains: BTreeMap::from([(
                "system".into(),
                DomainPolicy {
                    managed_limit: 64 << 30,
                    free_reserve: 16 << 30,
                    host_kv_limit: Some(8 << 30),
                    parked_limit: Some(32 << 30),
                    memory: DomainMemory::Distinct,
                    device: None,
                },
            )]),
            max_parked: 16,
            observation_ttl_ms: 10_000,
            planner_max_states: 65_536,
            queue: QueuePolicy {
                max_pending_per_deployment: 4_096,
                max_pending_total: 16_384,
                max_buffered_bytes_total: crate::inference_limits::MAX_BODY_BYTES as i64,
                request_deadline_ms: 3_600_000,
                admission_window_ms: 30_000,
                stream_idle_ms: 3_600_000,
            },
            device_sharing: Sharing::Shared,
            device_sharing_overrides: BTreeMap::from([("gpu0".into(), Sharing::Exclusive)]),
            parked_growth_limit: ParkedGrowthLimit::Auto,
        };
        (context, controls)
    }

    // T19 T47: the exact host memory ceiling is valid, one byte over is not.
    #[test]
    fn structural_validation_accepts_exact_maxima_and_zero_optional_limits() {
        let (context, mut controls) = fixture();
        assert!(controls.validate(&context).is_ok());
        controls.domains.get_mut("system").unwrap().free_reserve = 0;
        controls.domains.get_mut("system").unwrap().host_kv_limit = Some(0);
        controls.domains.get_mut("system").unwrap().parked_limit = Some(0);
        assert!(controls.validate(&context).is_ok());
    }

    // T19 T47: configured limits cannot remove the host's hard ceiling.
    #[test]
    fn structural_validation_rejects_one_over_and_zero_positive_bounds() {
        let (context, controls) = fixture();
        let mut cases = Vec::new();
        let mut value = controls.clone();
        value.max_parked = 17;
        cases.push(value);
        let mut value = controls.clone();
        value.observation_ttl_ms = 10_001;
        cases.push(value);
        let mut value = controls.clone();
        value.planner_max_states = 65_537;
        cases.push(value);
        let mut value = controls.clone();
        value.queue.max_pending_per_deployment = 4_097;
        cases.push(value);
        let mut value = controls.clone();
        value.queue.max_pending_total = 16_385;
        cases.push(value);
        let mut value = controls.clone();
        value.queue.max_buffered_bytes_total = crate::inference_limits::MAX_BODY_BYTES as i64 + 1;
        cases.push(value);
        let mut value = controls.clone();
        value.queue.request_deadline_ms = 3_600_001;
        cases.push(value);
        let mut value = controls.clone();
        value.queue.admission_window_ms = 30_001;
        cases.push(value);
        for value in cases {
            assert!(value.validate(&context).is_err());
        }
        let mut value = controls.clone();
        value.domains.get_mut("system").unwrap().managed_limit = 0;
        assert!(value.validate(&context).is_err());
        let mut value = controls.clone();
        value.observation_ttl_ms = 0;
        assert!(value.validate(&context).is_err());
        let mut value = controls.clone();
        value.planner_max_states = 0;
        assert!(value.validate(&context).is_err());
        // SPEC §10 (owner decision 2026-10-08): no waiting is a valid bound.
        let mut value = controls.clone();
        value.queue.max_pending_per_deployment = 0;
        assert!(value.validate(&context).is_ok());
        let mut value = controls.clone();
        value.queue.max_pending_total = 0;
        assert!(value.validate(&context).is_err());
        let mut value = controls.clone();
        value.queue.max_buffered_bytes_total = 0;
        assert!(value.validate(&context).is_err());
        let mut value = controls.clone();
        value.queue.request_deadline_ms = 0;
        assert!(value.validate(&context).is_err());
        let mut value = controls;
        value.queue.admission_window_ms = 0;
        assert!(value.validate(&context).is_err());
    }

    #[test]
    fn structural_validation_rejects_negative_categories_and_queue_inversions() {
        let (context, controls) = fixture();
        let mut value = controls.clone();
        value.domains.get_mut("system").unwrap().free_reserve = -1;
        assert!(value.validate(&context).is_err());
        let mut value = controls.clone();
        value.domains.get_mut("system").unwrap().host_kv_limit = Some(-1);
        assert!(value.validate(&context).is_err());
        let mut value = controls.clone();
        value.domains.get_mut("system").unwrap().parked_limit = Some(-1);
        assert!(value.validate(&context).is_err());
        let mut value = controls.clone();
        value.queue.max_pending_per_deployment = value.queue.max_pending_total + 1;
        assert!(value.validate(&context).is_err());
        let mut value = controls;
        value.queue.admission_window_ms = value.queue.request_deadline_ms + 1;
        assert!(value.validate(&context).is_err());
    }

    #[test]
    fn structural_validation_rejects_membership_mapping_endpoint_and_sharing_errors() {
        let (context, controls) = fixture();
        let mut bad_context = context.clone();
        bad_context.host_id.clear();
        assert!(controls.validate(&bad_context).is_err());
        let mut bad_context = context.clone();
        bad_context.domain_ids.insert("extra".into());
        assert!(controls.validate(&bad_context).is_err());
        let mut bad_context = context.clone();
        bad_context
            .device_domains
            .insert("gpu1".into(), "missing".into());
        assert!(controls.validate(&bad_context).is_err());
        let mut bad_context = context.clone();
        bad_context.endpoint_port_range.start = 0;
        assert!(controls.validate(&bad_context).is_err());
        let mut value = controls.clone();
        value.device_sharing_overrides.clear();
        assert!(value.validate(&context).is_err());
        let mut value = controls.clone();
        value
            .domains
            .insert("extra".into(), value.domains["system"].clone());
        assert!(value.validate(&context).is_err());
        let mut value = controls.clone();
        value
            .device_sharing_overrides
            .insert("gpu1".into(), Sharing::Exclusive);
        assert!(value.validate(&context).is_err());
        let mut value = controls;
        value.device_sharing = Sharing::Exclusive;
        value
            .device_sharing_overrides
            .insert("gpu0".into(), Sharing::Shared);
        assert!(value.validate(&context).is_err());
    }

    #[test]
    fn structural_validation_rejects_context_domain_missing_from_controls() {
        let (mut context, controls) = fixture();
        context.domain_ids.insert("gpu-memory:0".into());
        assert!(controls.validate(&context).is_err());
    }

    #[test]
    fn structural_validation_rejects_control_domain_missing_from_context() {
        let (context, mut controls) = fixture();
        controls
            .domains
            .insert("gpu-memory:0".into(), controls.domains["system"].clone());
        assert!(controls.validate(&context).is_err());
    }

    #[test]
    fn structural_validation_rejects_context_device_missing_from_controls() {
        let (mut context, controls) = fixture();
        context
            .device_domains
            .insert("gpu1".into(), "system".into());
        assert!(controls.validate(&context).is_err());
    }

    #[test]
    fn structural_validation_rejects_control_device_missing_from_context() {
        let (context, mut controls) = fixture();
        controls
            .device_sharing_overrides
            .insert("gpu1".into(), Sharing::Exclusive);
        assert!(controls.validate(&context).is_err());
    }

    #[test]
    fn host_projection_preserves_every_owned_field_and_isolates_other_authority() {
        let host = host();
        let context = ResourceContext::from_host(&host);
        let controls = ResourceControls::from_host(&host);
        assert_eq!(context.host_id, "host-a");
        assert_eq!(context.domain_ids, BTreeSet::from(["system".into()]));
        assert_eq!(
            context.device_domains,
            BTreeMap::from([("gpu0".into(), "system".into())])
        );
        assert_eq!(controls.domains["system"].managed_limit, 64 << 30);
        assert_eq!(
            controls.device_sharing_overrides["gpu0"],
            Sharing::Exclusive
        );
        assert!(controls.validate(&context).is_ok());
        let encoded = serde_json::to_string(&controls).unwrap();
        assert!(!encoded.contains("hardware-secret-owner"));
        assert!(!encoded.contains("environment-secret-owner"));
        assert!(!encoded.contains("qualification"));
    }
}
