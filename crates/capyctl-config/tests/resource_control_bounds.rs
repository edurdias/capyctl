use capyctl_config::effective::{DomainMemory, DomainPolicy, PortRange, QueuePolicy, Sharing};
use capyctl_config::parked_growth::ParkedGrowthLimit;
use capyctl_config::resource_controls::{ResourceContext, ResourceControls};
use capyctl_config::ConfigErrorCode;
use std::collections::{BTreeMap, BTreeSet};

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
                managed_limit: 1,
                free_reserve: 0,
                host_kv_limit: Some(0),
                parked_limit: Some(0),
                memory: DomainMemory::Distinct,
                device: None,
            },
        )]),
        max_parked: 0,
        observation_ttl_ms: 1,
        planner_max_states: 1,
        queue: QueuePolicy {
            max_pending_per_deployment: 0,
            max_pending_total: 16_384,
            max_buffered_bytes_total: 1,
            request_deadline_ms: 3_600_000,
            admission_window_ms: 1,
            stream_idle_ms: 1_000,
        },
        device_sharing: Sharing::Shared,
        device_sharing_overrides: BTreeMap::from([("gpu0".into(), Sharing::Exclusive)]),
        parked_growth_limit: ParkedGrowthLimit::Auto,
    };
    (context, controls)
}

fn assert_diagnostic(
    controls: &ResourceControls,
    context: &ResourceContext,
    path: &str,
    detail: &str,
) {
    let error = controls.validate(context).unwrap_err();
    assert_eq!(error.path, path);
    assert_eq!(error.detail, detail);
    assert!(error.to_string().contains(path));
    assert!(error.to_string().contains(detail));
}

fn assert_bounds(
    path: &str,
    invalid: &[i64],
    accepted: &[i64],
    range: &str,
    set: impl Fn(&mut ResourceControls, i64),
) {
    for value in invalid {
        let unit = if range.ends_with(" bytes") {
            " bytes"
        } else if range.ends_with(" ms") {
            " ms"
        } else {
            ""
        };
        let (context, mut controls) = fixture();
        set(&mut controls, *value);
        assert_eq!(
            controls.validate(&context).unwrap_err().code,
            ConfigErrorCode::InvalidValue
        );
        assert_diagnostic(
            &controls,
            &context,
            path,
            &format!("given {value}{unit}; allowed range: {range}"),
        );
    }
    for value in accepted {
        let (context, mut controls) = fixture();
        set(&mut controls, *value);
        assert!(controls.validate(&context).is_ok(), "{path} = {value}");
    }
}

// T19 T47: each bound keeps its accepted endpoints and names its own failure.
#[test]
fn managed_limit_bound_diagnostic() {
    assert_bounds(
        "resource_policy.domains.system.managed_limit",
        &[-1, 0],
        &[1, i64::MAX],
        "1 to 9223372036854775807 bytes",
        |controls, value| controls.domains.get_mut("system").unwrap().managed_limit = value,
    );
}

#[test]
fn free_reserve_bound_diagnostic() {
    assert_bounds(
        "resource_policy.domains.system.free_reserve",
        &[-1],
        &[0, i64::MAX],
        "0 to 9223372036854775807 bytes",
        |controls, value| controls.domains.get_mut("system").unwrap().free_reserve = value,
    );
}

#[test]
fn host_kv_limit_bound_diagnostic() {
    assert_bounds(
        "resource_policy.domains.system.host_kv_limit",
        &[-1],
        &[0, i64::MAX],
        "0 to 9223372036854775807 bytes",
        |controls, value| controls.domains.get_mut("system").unwrap().host_kv_limit = Some(value),
    );
    let (context, mut controls) = fixture();
    controls.domains.get_mut("system").unwrap().host_kv_limit = None;
    assert!(controls.validate(&context).is_ok());
}

#[test]
fn parked_limit_bound_diagnostic() {
    assert_bounds(
        "resource_policy.domains.system.parked_limit",
        &[-1],
        &[0, i64::MAX],
        "0 to 9223372036854775807 bytes",
        |controls, value| controls.domains.get_mut("system").unwrap().parked_limit = Some(value),
    );
    let (context, mut controls) = fixture();
    controls.domains.get_mut("system").unwrap().parked_limit = None;
    assert!(controls.validate(&context).is_ok());
}

#[test]
fn max_parked_bound_diagnostic() {
    assert_bounds(
        "resource_policy.max_parked",
        &[17],
        &[0, 16],
        "0 to 16",
        |controls, value| controls.max_parked = value as u32,
    );
}

#[test]
fn observation_ttl_bound_diagnostic() {
    assert_bounds(
        "resource_policy.observation_ttl",
        &[0, 10_001],
        &[1, 10_000],
        "1 to 10000 ms",
        |controls, value| controls.observation_ttl_ms = value,
    );
}

#[test]
fn planner_max_states_bound_diagnostic() {
    assert_bounds(
        "resource_policy.planner_max_states",
        &[0, 65_537],
        &[1, 65_536],
        "1 to 65536",
        |controls, value| controls.planner_max_states = value as u32,
    );
}

#[test]
fn max_pending_per_deployment_bound_diagnostic() {
    assert_bounds(
        "resource_policy.queue.max_pending_per_deployment",
        &[4_097],
        &[0, 4_096],
        "0 to 4096",
        |controls, value| controls.queue.max_pending_per_deployment = value as u32,
    );
}

#[test]
fn max_pending_total_bound_diagnostic() {
    assert_bounds(
        "resource_policy.queue.max_pending_total",
        &[0, 16_385],
        &[1, 16_384],
        "1 to 16384",
        |controls, value| controls.queue.max_pending_total = value as u32,
    );
}

#[test]
fn max_buffered_bytes_total_bound_diagnostic() {
    assert_bounds(
        "resource_policy.queue.max_buffered_bytes_total",
        &[0, 536_870_913],
        &[1, 536_870_912],
        "1 to 536870912 bytes",
        |controls, value| controls.queue.max_buffered_bytes_total = value,
    );
}

#[test]
fn request_deadline_bound_diagnostic() {
    assert_bounds(
        "resource_policy.queue.request_deadline",
        &[0, 3_600_001, 43_200_000],
        &[1, 3_600_000],
        "1 to 3600000 ms",
        |controls, value| controls.queue.request_deadline_ms = value,
    );
}

#[test]
fn admission_window_bound_diagnostic() {
    assert_bounds(
        "resource_policy.queue.admission_window",
        &[0, 30_001],
        &[1, 30_000],
        "1 to 30000 ms",
        |controls, value| controls.queue.admission_window_ms = value,
    );
}

#[test]
fn stream_idle_timeout_bound_diagnostic() {
    assert_bounds(
        "resource_policy.queue.stream_idle_timeout",
        &[999, 3_600_001],
        &[1_000, 3_600_000],
        "1000 to 3600000 ms",
        |controls, value| controls.queue.stream_idle_ms = value,
    );
}

#[test]
fn pending_queue_relationship_bound_diagnostic() {
    let (context, mut controls) = fixture();
    controls.queue.max_pending_total = 100;
    controls.queue.max_pending_per_deployment = 101;
    assert_eq!(
        controls.validate(&context).unwrap_err().code,
        ConfigErrorCode::UnsupportedCombination
    );
    assert_diagnostic(
        &controls,
        &context,
        "resource_policy.queue.max_pending_per_deployment",
        "given 101; allowed range: 0 to 100 (resource_policy.queue.max_pending_total = 100)",
    );
    controls.queue.max_pending_per_deployment = 100;
    assert!(controls.validate(&context).is_ok());
}

#[test]
fn admission_deadline_relationship_bound_diagnostic() {
    let (context, mut controls) = fixture();
    controls.queue.request_deadline_ms = 100;
    controls.queue.admission_window_ms = 101;
    assert_eq!(
        controls.validate(&context).unwrap_err().code,
        ConfigErrorCode::UnsupportedCombination
    );
    assert_diagnostic(
        &controls,
        &context,
        "resource_policy.queue.admission_window",
        "given 101 ms; allowed range: 1 to 100 ms (resource_policy.queue.request_deadline = 100 ms)",
    );
    controls.queue.admission_window_ms = 100;
    assert!(controls.validate(&context).is_ok());
}

#[test]
fn parked_growth_percent_bound_diagnostic() {
    let (context, mut controls) = fixture();
    controls.parked_growth_limit = ParkedGrowthLimit::Percent(10_001);
    assert_diagnostic(
        &controls,
        &context,
        "resource_policy.parked_growth_limit",
        "given 10001%; allowed range: 0% to 10000%",
    );
    for value in [
        ParkedGrowthLimit::Percent(0),
        ParkedGrowthLimit::Percent(10_000),
        ParkedGrowthLimit::Auto,
        ParkedGrowthLimit::Off,
    ] {
        controls.parked_growth_limit = value;
        assert!(controls.validate(&context).is_ok());
    }
}

#[test]
fn parked_growth_bytes_bound_diagnostic() {
    assert_bounds(
        "resource_policy.parked_growth_limit",
        &[-1],
        &[0, i64::MAX],
        "0 to 9223372036854775807 bytes",
        |controls, value| controls.parked_growth_limit = ParkedGrowthLimit::Bytes(value),
    );
}

#[test]
fn device_sharing_relationship_bound_diagnostic() {
    let (context, mut controls) = fixture();
    controls.device_sharing = Sharing::Exclusive;
    controls
        .device_sharing_overrides
        .insert("gpu0".into(), Sharing::Shared);
    assert_diagnostic(
        &controls,
        &context,
        "resource_policy.devices.gpu0.sharing",
        "given shared; allowed exclusive when resource_policy.device_sharing is exclusive",
    );
    controls
        .device_sharing_overrides
        .insert("gpu0".into(), Sharing::Exclusive);
    assert!(controls.validate(&context).is_ok());
    controls.device_sharing = Sharing::Shared;
    controls
        .device_sharing_overrides
        .insert("gpu0".into(), Sharing::Shared);
    assert!(controls.validate(&context).is_ok());
}

#[test]
fn endpoint_port_start_bound_diagnostic() {
    let (mut context, controls) = fixture();
    context.endpoint_port_range.start = 0;
    assert_diagnostic(
        &controls,
        &context,
        "resource_policy.endpoint_port_range.start",
        "given 0; allowed range: 1 to 65535",
    );
    context.endpoint_port_range.start = 1;
    assert!(controls.validate(&context).is_ok());
    context.endpoint_port_range.start = u16::MAX;
    context.endpoint_port_range.end = u16::MAX;
    assert!(controls.validate(&context).is_ok());
}

#[test]
fn endpoint_port_end_relationship_bound_diagnostic() {
    let (mut context, controls) = fixture();
    context.endpoint_port_range.end = 19_999;
    assert_eq!(
        controls.validate(&context).unwrap_err().code,
        ConfigErrorCode::UnsupportedCombination
    );
    assert_diagnostic(
        &controls,
        &context,
        "resource_policy.endpoint_port_range.end",
        "given 19999; allowed range: 20000 to 65535 (resource_policy.endpoint_port_range.start = 20000)",
    );
    context.endpoint_port_range.end = 20_000;
    assert!(controls.validate(&context).is_ok());
}

// T03 T19 T47: every printed resource field leads back to an editable
// document key, including a host document validated by the remote server.
fn document_bound_diagnostics(scoped: bool) {
    use capyctl_config::effective::{compose_resource_policy, normalize_host_policy};
    use capyctl_config::remote_resources::{local_host_document, scope_host_document};
    use capyctl_config::remote_roles::HostConfig;
    use serde_json::json;

    let (context, controls) = fixture();
    let mut document: serde_json::Value =
        serde_json::from_str(&HostConfig::template(std::path::Path::new("/home/me/host"))).unwrap();
    document["hardware_fingerprint"] = json!("hardware");
    document["environment_fingerprint"] = json!("environment");
    document["resource_policy"] = compose_resource_policy(&controls, &context);
    let validate = |document: &serde_json::Value| {
        let parsed = HostConfig::parse(&document.to_string())?;
        let host = if scoped {
            scope_host_document("host-a", &parsed.document)?
        } else {
            local_host_document(&parsed.document)?
        };
        normalize_host_policy(&host)
    };
    validate(&document).expect("valid host document");

    for (field, invalid, repaired) in [
        ("domains.system.managed_limit", json!("1.5B"), json!("1B")),
        ("domains.system.free_reserve", json!("1.5B"), json!("0B")),
        ("domains.system.host_kv_limit", json!("1.5B"), json!("0B")),
        ("domains.system.parked_limit", json!("1.5B"), json!("0B")),
        ("observation_ttl", json!("1.5ms"), json!("10000ms")),
        ("queue.max_buffered_bytes_total", json!("1.5B"), json!("1B")),
        ("queue.request_deadline", json!("1.5ms"), json!("3600000ms")),
        ("queue.admission_window", json!("1.5ms"), json!("1ms")),
        ("queue.stream_idle_timeout", json!("1.5ms"), json!("1000ms")),
        ("domains.system.managed_limit", json!("0B"), json!("1B")),
        ("domains.system.free_reserve", json!("-1B"), json!("0B")),
        ("domains.system.host_kv_limit", json!("-1B"), json!("0B")),
        ("domains.system.parked_limit", json!("-1B"), json!("0B")),
        ("max_parked", json!(17), json!(16)),
        ("observation_ttl", json!("10001ms"), json!("10000ms")),
        ("planner_max_states", json!(65537), json!(65536)),
        ("queue.max_pending_per_deployment", json!(4097), json!(4096)),
        ("queue.max_pending_total", json!(0), json!(1)),
        (
            "queue.max_buffered_bytes_total",
            json!("536870913B"),
            json!("536870912B"),
        ),
        (
            "queue.request_deadline",
            json!("3600001ms"),
            json!("3600000ms"),
        ),
        ("queue.admission_window", json!("30001ms"), json!("30000ms")),
        ("queue.stream_idle_timeout", json!("999ms"), json!("1000ms")),
        ("parked_growth_limit", json!("10001%"), json!("10000%")),
        ("endpoint_port_range.start", json!(0), json!(1)),
        ("endpoint_port_range.end", json!(19999), json!(20000)),
        ("devices.gpu0.sharing", json!("shared"), json!("exclusive")),
    ] {
        let path = format!("resource_policy.{field}");
        let pointer = format!("/{}", path.replace('.', "/"));
        let mut refused = document.clone();
        if field == "devices.gpu0.sharing" {
            refused["resource_policy"]["device_sharing"] = json!("exclusive");
        }
        // Optional defaults are deliberately absent from encoded policies.
        let mut parent = &mut refused;
        let parts: Vec<_> = path.split('.').collect();
        for key in &parts[..parts.len() - 1] {
            parent = &mut parent[*key];
        }
        parent[parts[parts.len() - 1]] = invalid;
        let error = validate(&refused).unwrap_err();
        assert_eq!(error.path, path, "scoped={scoped}: {error}");
        assert!(error.to_string().contains(&format!("`{path}`")));
        // Follow the printed field path, repair it, serialize and parse again.
        *refused.pointer_mut(&pointer).expect("printed path exists") = repaired;
        validate(&refused).unwrap_or_else(|error| panic!("{path}: {error}"));
    }

    // Relationship diagnostics name both document fields, not internal ids.
    for (field, other, invalid, other_value, repaired) in [
        (
            "queue.max_pending_per_deployment",
            "queue.max_pending_total",
            json!(101),
            json!(100),
            json!(100),
        ),
        (
            "queue.admission_window",
            "queue.request_deadline",
            json!("101ms"),
            json!("100ms"),
            json!("100ms"),
        ),
    ] {
        let mut refused = document.clone();
        let path = format!("resource_policy.{field}");
        let other_path = format!("resource_policy.{other}");
        let pointer = format!("/{}", path.replace('.', "/"));
        let other_pointer = format!("/{}", other_path.replace('.', "/"));
        *refused.pointer_mut(&pointer).unwrap() = invalid;
        *refused.pointer_mut(&other_pointer).unwrap() = other_value;
        let error = validate(&refused).unwrap_err();
        assert_eq!(error.path, path);
        assert!(error.detail.contains(&other_path), "{error}");
        assert!(refused.pointer(&other_pointer).is_some());
        *refused.pointer_mut(&pointer).unwrap() = repaired;
        validate(&refused).unwrap();
    }
}

#[test]
fn host_document_bound_paths_round_trip() {
    document_bound_diagnostics(false);
}

#[test]
fn server_scoped_host_document_bound_paths_round_trip() {
    document_bound_diagnostics(true);
}
