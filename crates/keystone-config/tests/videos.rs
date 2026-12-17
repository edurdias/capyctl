//! ADR 0053 acceptance tests for video generation configuration, custom
//! manifest validation, native engine refusals, and SSRF-hardened callback
//! policy validation (T77, T79).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use keystone_config::custom::{CustomManifest, CustomProfile, ManifestInputKind};
use keystone_config::effective::{
    decode_effective_snapshot, resolve_effective_with_checkpoint, CheckpointFacts, DeploymentApi,
    InstallationDrift, Residency,
};
use keystone_config::registration::{custom_profile_document, CustomProfileSpec};
use keystone_config::videos::{
    sign_callback_payload, validate_callback_url, validate_resolved_ip, CallbackRefusal,
    VideoCallbacksPolicy, VideoInputKind, CAPABILITY_MISSING,
};
use serde_json::{json, Value};

fn video_manifest() -> Value {
    json!({
        "kind": "custom_engine",
        "schema_version": 1,
        "api": "videos",
        "inputs": ["image", "text"],
        "max_concurrent_jobs": 2,
        "args": ["--host", "{host}", "--port", "{port}", "--model", "{served_name}", "--model-dir", "{model_dir}"],
        "health": "/health",
        "env": {"VIDEO_KEY": "{api_key}"}
    })
}

fn fixture_video_deployment() -> (Value, Value) {
    let all: Value = serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let (mut deployment, mut host) = (all["deployment"].clone(), all["host"].clone());
    host["runtime_profiles"]["vllm-native"] = host["runtime_profiles"]["local"].clone();
    host["runtime_profiles"]["local"] = custom_profile_document(&CustomProfileSpec {
        executable: "/opt/video-engine/serve".into(),
        custom: CustomProfile::new(CustomManifest::from_value(video_manifest()).unwrap()),
        installation_drift: InstallationDrift::Warn,
        env: Default::default(),
        approved_env: vec![],
    });
    deployment["runtime_profile_revision"] = 1.into();
    deployment["request_deadline"] = "600s".into();
    deployment["api"] = "videos".into();
    deployment["engine_config"] = json!({});
    deployment.as_object_mut().unwrap().remove("residency");
    (deployment, host)
}

fn resolve(
    deployment: &Value,
    host: &Value,
) -> Result<keystone_config::effective::EffectiveDeployment, keystone_config::ConfigError> {
    resolve_effective_with_checkpoint(
        deployment,
        host,
        CheckpointFacts {
            weights_bytes: Some(3_000_000_000),
            ..Default::default()
        },
    )
}

// T77: custom video manifest validation, canonical ordering, and frozen snapshot round-trip.
#[test]
fn t77_video_manifest_validates_canonicalizes_and_freezes() {
    let m1 = CustomManifest::from_value(video_manifest()).unwrap();
    assert_eq!(m1.api, DeploymentApi::Videos);
    assert_eq!(
        m1.video_inputs(),
        vec![VideoInputKind::Text, VideoInputKind::Image]
    );
    assert_eq!(m1.max_concurrent_jobs(), 2);

    // Reordered inputs produce the exact same canonical order and digest.
    let mut reordered = video_manifest();
    reordered["inputs"] = json!(["text", "image"]);
    let m2 = CustomManifest::from_value(reordered).unwrap();
    assert_eq!(m1.digest(), m2.digest());

    // Missing health path is refused for api: videos.
    let mut no_health = video_manifest();
    no_health.as_object_mut().unwrap().remove("health");
    assert!(CustomManifest::from_value(no_health).is_err());

    // Missing or empty inputs are refused.
    let mut no_inputs = video_manifest();
    no_inputs.as_object_mut().unwrap().remove("inputs");
    assert!(CustomManifest::from_value(no_inputs).is_err());
    let mut empty_inputs = video_manifest();
    empty_inputs["inputs"] = json!([]);
    assert!(CustomManifest::from_value(empty_inputs).is_err());

    // PDF input and extraction field_types are forbidden on api: videos.
    let mut pdf_input = video_manifest();
    pdf_input["inputs"] = json!(["text", "pdf"]);
    assert!(CustomManifest::from_value(pdf_input).is_err());
    let mut with_fields = video_manifest();
    with_fields["field_types"] = json!(["number"]);
    assert!(CustomManifest::from_value(with_fields).is_err());

    // Duplicate inputs and out-of-range max_concurrent_jobs are refused.
    let mut dup_inputs = video_manifest();
    dup_inputs["inputs"] = json!(["text", "text"]);
    assert!(CustomManifest::from_value(dup_inputs).is_err());
    let mut zero_jobs = video_manifest();
    zero_jobs["max_concurrent_jobs"] = json!(0);
    assert!(CustomManifest::from_value(zero_jobs).is_err());
    let mut too_many_jobs = video_manifest();
    too_many_jobs["max_concurrent_jobs"] = json!(17);
    assert!(CustomManifest::from_value(too_many_jobs).is_err());

    // Non-video manifests forbid max_concurrent_jobs and keep exact digests.
    let mut chat = json!({
        "kind": "custom_engine",
        "schema_version": 1,
        "api": "chat",
        "args": ["--host", "{host}", "--port", "{port}", "--model-dir", "{model_dir}"]
    });
    let parsed_chat = CustomManifest::from_value(chat.clone()).unwrap();
    assert!(serde_json::to_value(&parsed_chat)
        .unwrap()
        .get("max_concurrent_jobs")
        .is_none());
    chat["max_concurrent_jobs"] = json!(2);
    assert!(CustomManifest::from_value(chat).is_err());

    // Resolve and freeze effective snapshot.
    let (deployment, host) = fixture_video_deployment();
    let effective = resolve(&deployment, &host).unwrap();
    assert_eq!(effective.api, DeploymentApi::Videos);
    assert_eq!(effective.residency, Residency::RestartOnly);
    let frozen = decode_effective_snapshot(&serde_json::to_string(&effective).unwrap()).unwrap();
    assert_eq!(frozen, effective);
    let frozen_custom = frozen.profile.custom.unwrap();
    assert_eq!(
        frozen_custom.manifest.inputs,
        Some(vec![ManifestInputKind::Text, ManifestInputKind::Image])
    );
    assert_eq!(frozen_custom.manifest.max_concurrent_jobs(), 2);
}

// T77: native engines and deep-park residency are refused for api: videos.
#[test]
fn t77_native_engines_and_deep_park_are_refused_for_videos() {
    let (mut deployment, host) = fixture_video_deployment();
    deployment["runtime_profile"] = json!("vllm-native");
    let err = resolve(&deployment, &host).unwrap_err();
    assert!(
        err.to_string().contains(CAPABILITY_MISSING),
        "expected {CAPABILITY_MISSING}, got: {err}"
    );

    let (mut deep_dep, host) = fixture_video_deployment();
    deep_dep["residency"] = json!("deep");
    let err = resolve(&deep_dep, &host).unwrap_err();
    assert!(
        err.to_string().contains("capability_missing:deep_park")
            || err.to_string().contains("restart_only")
            || err.to_string().contains("deep"),
        "expected deep park refusal, got: {err}"
    );
}

// T79: outbound callback URL policy, SSRF IP checks, and HMAC signing.
#[test]
fn t79_callback_policy_ssrf_and_hmac_signing() {
    let disabled = VideoCallbacksPolicy::default();
    assert_eq!(
        validate_callback_url("https://hooks.example.test/video", &disabled),
        Err(CallbackRefusal::Disabled)
    );

    let policy = VideoCallbacksPolicy {
        enabled: true,
        allowed_hosts: vec![
            "hooks.example.test".into(),
            "*.notify.example.test".into(),
            "127.0.0.1".into(),
        ],
        allow_http_loopback: true,
        ..VideoCallbacksPolicy::default()
    };

    // Allowed HTTPS exact host and wildcard subdomain.
    assert!(validate_callback_url("https://hooks.example.test/cb", &policy).is_ok());
    assert!(validate_callback_url("https://a.notify.example.test/cb", &policy).is_ok());
    // Allowed HTTP loopback when allow_http_loopback is true.
    assert!(validate_callback_url("http://127.0.0.1:9000/cb", &policy).is_ok());

    // Disallowed: plain HTTP to non-loopback, unlisted host, userinfo, non-HTTP scheme.
    assert!(matches!(
        validate_callback_url("http://hooks.example.test/cb", &policy),
        Err(CallbackRefusal::Disallowed(_))
    ));
    assert!(matches!(
        validate_callback_url("https://evil.example.test/cb", &policy),
        Err(CallbackRefusal::Disallowed(_))
    ));
    assert!(matches!(
        validate_callback_url("https://user:pass@hooks.example.test/cb", &policy),
        Err(CallbackRefusal::Disallowed(_))
    ));
    assert!(matches!(
        validate_callback_url("file:///etc/passwd", &policy),
        Err(CallbackRefusal::Disallowed(_))
    ));

    // Resolved IP SSRF checks: cloud metadata, RFC1918, link-local, ULA, multicast denied.
    for blocked in [
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
        IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1)),
    ] {
        assert!(
            validate_resolved_ip(blocked, &policy).is_err(),
            "expected {blocked} to be denied"
        );
    }
    // Loopback IP allowed because allow_http_loopback is true; public IP allowed.
    assert!(validate_resolved_ip(IpAddr::V4(Ipv4Addr::LOCALHOST), &policy).is_ok());
    assert!(validate_resolved_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), &policy).is_ok());

    // Loopback denied when allow_http_loopback is false and not CIDR-allowlisted.
    let strict = VideoCallbacksPolicy {
        enabled: true,
        allowed_hosts: vec!["hooks.example.test".into()],
        allow_http_loopback: false,
        ..VideoCallbacksPolicy::default()
    };
    assert!(validate_resolved_ip(IpAddr::V4(Ipv4Addr::LOCALHOST), &strict).is_err());

    // HMAC-SHA256 deterministic signature format.
    let sig1 = sign_callback_payload(b"top-secret", 1_700_000_000, br#"{"status":"completed"}"#);
    let sig2 = sign_callback_payload(b"top-secret", 1_700_000_000, br#"{"status":"completed"}"#);
    let sig_diff =
        sign_callback_payload(b"other-secret", 1_700_000_000, br#"{"status":"completed"}"#);
    assert!(sig1.starts_with("sha256="));
    assert_eq!(sig1.len(), "sha256=".len() + 64);
    assert_eq!(sig1, sig2);
    assert_ne!(sig1, sig_diff);
}
