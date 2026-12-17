//! SPEC §§10, 17 (owner decision 2026-10-08): the management load read joins
//! the router's counts, the host-reported samples and the running limit
//! Keystone derives. CPU tests with in-memory doubles; they never qualify a
//! native engine.
use std::sync::Arc;

use keystone_config::context_fit::{MaxRunning, MaxRunningSource};
use keystone_controller::load_table::{LoadTable, LOAD_RETAIN_MS, LOAD_STALE_AFTER_MS};
use keystone_protocol::reports::{EngineLoad, LmcacheSample, LoadReport, LoadSample};
use keystone_router::admission::InFlight;
use keystone_router::capacity::capacity_report;
use keystone_router::queue::WaitLimits;
use keystone_store::snapshot::{DeploymentCapacity, InstanceCapacity};
use serde_json::json;

const NOW: i64 = 1_800_000_000_000;

fn deployment() -> DeploymentCapacity {
    DeploymentCapacity {
        id: "dep-1".into(),
        name: "chat".into(),
        request_limit: None,
        max_running: Some(MaxRunning {
            count: Some(32),
            source: MaxRunningSource::Default,
            reason: None,
        }),
        instances: vec![
            InstanceCapacity {
                index: 0,
                host_id: Some("h1".into()),
                generation: Some(7),
                observed_state: "ready".into(),
            },
            // Its sample arrives from another host than the one it is placed on.
            InstanceCapacity {
                index: 1,
                host_id: Some("h2".into()),
                generation: Some(8),
                observed_state: "ready".into(),
            },
            InstanceCapacity {
                index: 2,
                host_id: None,
                generation: None,
                observed_state: "parked".into(),
            },
        ],
    }
}

fn sample(generation: i64, max_running: Option<u32>) -> LoadSample {
    LoadSample {
        deployment_id: "dep-1".into(),
        generation,
        owned_handle: format!("launch-{generation}"),
        sampled_at_ms: NOW,
        ingress_in_flight: 2,
        engine: Some(EngineLoad {
            running: 3,
            waiting: 5,
            kv_usage_ppm: 410_000,
        }),
        latency: None,
        max_running,
    }
}

// T19 T34, SPEC §§10, 17: per deployment, the router's in-flight and waiting
// requests with their bounds; per instance, the latest sample of exactly that
// incarnation from its own host, with its age and freshness, and the engine's
// reported running limit in place of the derived one. A fresh sample turns
// stale after 3 s and is gone after 30 s; then the derived limit is shown and
// the sample is null, never zeros.
#[test]
fn the_load_read_reports_fresh_then_stale_then_no_sample() {
    let inflight = Arc::new(InFlight::with_wait_limits(WaitLimits {
        max_pending_per_deployment: 0,
        ..Default::default()
    }));
    inflight.increment("dep-1");
    inflight.increment("dep-1");
    let loads = LoadTable::new();
    loads
        .accept(
            "h1",
            LoadReport {
                host_id: "h1".into(),
                samples: vec![sample(7, Some(24)), sample(8, Some(99))],
                lmcache: Vec::new(),
            },
            NOW,
        )
        .unwrap();
    let deployments = [deployment()];

    let report = capacity_report(&deployments, &inflight, 32, Some(&loads), NOW + 500);
    assert_eq!(report["observed_at_ms"], NOW + 500);
    assert_eq!(report["stale_after_ms"], LOAD_STALE_AFTER_MS);
    let d = &report["deployments"][0];
    assert_eq!(d["deployment_id"], "dep-1");
    assert_eq!(
        d["router"],
        json!({"in_flight": 2, "in_flight_limit": 32, "waiting": 0, "waiting_limit": 0})
    );
    assert_eq!(d["max_running"], json!({"count": 32, "source": "default"}));
    let fresh = &d["instances"][0];
    assert_eq!(fresh["generation"], 7);
    assert_eq!(fresh["router_in_flight"], 0);
    assert_eq!(
        fresh["max_running"],
        json!({"count": 24, "source": "engine"})
    );
    assert_eq!(
        fresh["sample"],
        json!({"sampled_at_ms": NOW, "age_ms": 500, "fresh": true, "ingress_in_flight": 2,
               "engine": {"running": 3, "waiting": 5, "kv_usage_ppm": 410_000}})
    );
    // Another host's claim on an instance placed elsewhere is not its load.
    let other = &d["instances"][1];
    assert_eq!(other["sample"], json!(null));
    assert_eq!(
        other["max_running"],
        json!({"count": 32, "source": "default"})
    );
    let parked = &d["instances"][2];
    assert_eq!(parked["sample"], json!(null));
    assert_eq!(parked["generation"], json!(null));

    let stale = capacity_report(
        &deployments,
        &inflight,
        32,
        Some(&loads),
        NOW + LOAD_STALE_AFTER_MS + 1,
    );
    let sample = &stale["deployments"][0]["instances"][0]["sample"];
    assert_eq!(sample["fresh"], false, "{sample}");
    assert_eq!(sample["age_ms"], LOAD_STALE_AFTER_MS + 1);
    assert_eq!(
        sample["engine"]["running"], 3,
        "a stale figure is still shown"
    );

    let gone = capacity_report(
        &deployments,
        &inflight,
        32,
        Some(&loads),
        NOW + LOAD_RETAIN_MS + 1,
    );
    let instance = &gone["deployments"][0]["instances"][0];
    assert_eq!(instance["sample"], json!(null));
    assert_eq!(
        instance["max_running"],
        json!({"count": 32, "source": "default"})
    );
}

// T19 (SPEC §§10, 17, #240): the router's bound follows the deployment,
// never the engine's observed or fitted parallelism.
#[test]
fn router_capacity_uses_declared_concurrency_and_not_engine_running_limits() {
    let inflight = InFlight::default();
    let loads = LoadTable::new();
    loads
        .accept(
            "h1",
            LoadReport {
                host_id: "h1".into(),
                samples: vec![sample(7, Some(99))],
                lmcache: Vec::new(),
            },
            NOW,
        )
        .unwrap();
    for (declared, expected) in [(None, 32), (Some(2), 2), (Some(48), 48)] {
        let mut deployment = deployment();
        deployment.request_limit = declared;
        deployment.max_running.as_mut().unwrap().count = Some(8);
        let report = capacity_report(&[deployment], &inflight, 32, Some(&loads), NOW);
        let deployment = &report["deployments"][0];
        assert_eq!(deployment["router"]["in_flight_limit"], expected);
        assert_eq!(deployment["max_running"]["count"], 8);
        assert_eq!(deployment["instances"][0]["max_running"]["count"], 99);
    }
}

// SPEC §10, §17: an engine scrape that failed is unknown load (`engine: null`),
// and a read with no load table shows no sample at all.
#[test]
fn unknown_load_is_null_never_zero() {
    let inflight = InFlight::default();
    let loads = LoadTable::new();
    let mut unscraped = sample(7, None);
    unscraped.engine = None;
    loads
        .accept(
            "h1",
            LoadReport {
                host_id: "h1".into(),
                samples: vec![unscraped],
                lmcache: Vec::new(),
            },
            NOW,
        )
        .unwrap();
    let deployments = [deployment()];
    let report = capacity_report(&deployments, &inflight, 32, Some(&loads), NOW);
    let instance = &report["deployments"][0]["instances"][0];
    assert_eq!(instance["sample"]["engine"], json!(null));
    assert_eq!(instance["sample"]["fresh"], true);
    assert_eq!(instance["max_running"]["source"], "default");
    assert_eq!(report["deployments"][0]["router"]["waiting_limit"], 64);

    let unsampled = capacity_report(&deployments, &inflight, 32, None, NOW);
    assert_eq!(
        unsampled["deployments"][0]["instances"][0]["sample"],
        json!(null)
    );
    assert_eq!(
        capacity_report(&[], &inflight, 32, None, NOW)["deployments"],
        json!([])
    );
}

fn lmcache(generation: i64) -> LmcacheSample {
    LmcacheSample {
        deployment_id: "dep-1".into(),
        generation,
        owned_handle: format!("launch-{generation}"),
        sampled_at_ms: NOW,
        scrape_ok: true,
        used_bytes: Some(1_395_864_371),
        usage_ppm: Some(325_000),
        inflight_bytes: Some(0),
        alloc_failures: None,
        lookups: Some(260),
        hits: Some(212),
        l2_bytes: None,
        rss_bytes: Some(5 << 30),
        device_bytes: None,
    }
}

// T45 T34: ADR 0033 §12. Each instance of the load read carries the latest
// sample of its own LMCache server, for exactly its generation and as the
// host it is placed on reported it, beside its engine sample: fresh, then
// stale, then gone after the retention bound. An instance whose sample came
// from another host, one never activated and a read with no load table
// carry none.
#[test]
fn the_load_read_carries_each_instances_lmcache_sample_from_its_own_host() {
    let inflight = InFlight::default();
    let loads = LoadTable::new();
    loads
        .accept(
            "h1",
            LoadReport {
                host_id: "h1".into(),
                samples: vec![sample(7, None)],
                // Generation 8 is instance 1's, placed on h2.
                lmcache: vec![lmcache(7), lmcache(8)],
            },
            NOW,
        )
        .unwrap();
    let deployments = [deployment()];
    let report = capacity_report(&deployments, &inflight, 32, Some(&loads), NOW + 500);
    let instances = &report["deployments"][0]["instances"];
    assert_eq!(
        instances[0]["lmcache"],
        json!({
            "host_id": "h1",
            "owned_handle": "launch-7",
            "sampled_at_ms": NOW,
            "age_ms": 500,
            "fresh": true,
            "scrape_ok": true,
            "used_bytes": 1_395_864_371_u64,
            "usage_ppm": 325_000,
            "lookups": 260,
            "hits": 212,
            "alloc_failures": null,
            "l2_bytes": null,
            "rss_bytes": 5_u64 << 30,
            "device_bytes": null,
        })
    );
    assert_eq!(instances[0]["sample"]["engine"]["running"], 3);
    for index in [1, 2] {
        assert!(instances[index].get("lmcache").is_none(), "{report}");
    }

    let stale = capacity_report(
        &deployments,
        &inflight,
        32,
        Some(&loads),
        NOW + LOAD_STALE_AFTER_MS + 1,
    );
    let instance = &stale["deployments"][0]["instances"][0];
    assert_eq!(instance["lmcache"]["fresh"], false);
    assert_eq!(instance["lmcache"]["hits"], 212);
    let gone = capacity_report(
        &deployments,
        &inflight,
        32,
        Some(&loads),
        NOW + LOAD_RETAIN_MS + 1,
    );
    assert!(gone["deployments"][0]["instances"][0]
        .get("lmcache")
        .is_none());
    let unread = capacity_report(&deployments, &inflight, 32, None, NOW);
    assert!(unread["deployments"][0]["instances"][0]
        .get("lmcache")
        .is_none());
}
