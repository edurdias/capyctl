//! ADR 0053: custom-only asynchronous video generation models (`api: videos`),
//! declared input kinds, bounded artifact staging policy, and SSRF-hardened
//! outbound completion callback validation.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::effective::Residency;
use crate::engine_policy::Engine;
use crate::{ConfigError, ConfigErrorCode};

/// ADR 0053 §1: host capability (ADR 0017) required for `api: videos`.
pub const HOST_CAPABILITY: &str = "videos_v1";
/// ADR 0053 §1: closed refusal when a built-in native engine is selected.
pub const CAPABILITY_MISSING: &str = "capability_missing:videos";

/// ADR 0053 §2: default and upper bound on concurrent jobs per video instance.
pub const DEFAULT_MAX_CONCURRENT_JOBS: u32 = 1;
pub const MAX_CONCURRENT_JOBS_LIMIT: u32 = 16;

/// ADR 0053 §5: default execution and queue timeout bounds (seconds).
pub const DEFAULT_JOB_TIMEOUT_SECONDS: u64 = 30 * 60;
pub const MAX_JOB_TIMEOUT_SECONDS: u64 = 4 * 60 * 60;
pub const DEFAULT_QUEUE_TIMEOUT_SECONDS: u64 = 10 * 60;

/// ADR 0053 §6: bounded private artifact staging defaults and ceilings.
pub const DEFAULT_ARTIFACT_TTL_SECONDS: u64 = 60 * 60;
pub const MIN_ARTIFACT_TTL_SECONDS: u64 = 60;
pub const MAX_ARTIFACT_TTL_SECONDS: u64 = 24 * 60 * 60;
pub const DEFAULT_MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;
pub const HARD_MAX_ARTIFACT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const DEFAULT_MAX_TOTAL_ARTIFACT_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// ADR 0053 §7: default outbound webhook delivery bounds.
pub const DEFAULT_CALLBACK_TIMEOUT_SECONDS: u64 = 10;
pub const DEFAULT_CALLBACK_MAX_ATTEMPTS: u32 = 3;
pub const DEFAULT_CALLBACK_MAX_CONCURRENT: usize = 4;

/// ADR 0053 §2: accepted video input kinds, in canonical manifest order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoInputKind {
    Text,
    Image,
    Audio,
    Video,
}

impl VideoInputKind {
    pub const ALL: [Self; 4] = [Self::Text, Self::Image, Self::Audio, Self::Video];

    pub fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }
}

/// ADR 0053 §6: server/standalone policy for Keystone-owned staged video outputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoArtifactsPolicy {
    #[serde(default = "default_artifact_ttl_seconds")]
    pub ttl_seconds: u64,
    #[serde(default = "default_max_artifact_bytes")]
    pub max_artifact_bytes: u64,
    #[serde(default = "default_max_total_artifact_bytes")]
    pub max_total_bytes: u64,
}

fn default_artifact_ttl_seconds() -> u64 {
    DEFAULT_ARTIFACT_TTL_SECONDS
}
fn default_max_artifact_bytes() -> u64 {
    DEFAULT_MAX_ARTIFACT_BYTES
}
fn default_max_total_artifact_bytes() -> u64 {
    DEFAULT_MAX_TOTAL_ARTIFACT_BYTES
}

impl Default for VideoArtifactsPolicy {
    fn default() -> Self {
        Self {
            ttl_seconds: DEFAULT_ARTIFACT_TTL_SECONDS,
            max_artifact_bytes: DEFAULT_MAX_ARTIFACT_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_ARTIFACT_BYTES,
        }
    }
}

impl VideoArtifactsPolicy {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(MIN_ARTIFACT_TTL_SECONDS..=MAX_ARTIFACT_TTL_SECONDS).contains(&self.ttl_seconds) {
            return Err(invalid(
                "video_artifacts.ttl_seconds",
                format!(
                    "must be between {MIN_ARTIFACT_TTL_SECONDS} and {MAX_ARTIFACT_TTL_SECONDS} seconds"
                ),
            ));
        }
        if self.max_artifact_bytes == 0 || self.max_artifact_bytes > HARD_MAX_ARTIFACT_BYTES {
            return Err(invalid(
                "video_artifacts.max_artifact_bytes",
                format!("must be between 1 and {HARD_MAX_ARTIFACT_BYTES} bytes"),
            ));
        }
        if self.max_total_bytes < self.max_artifact_bytes {
            return Err(invalid(
                "video_artifacts.max_total_bytes",
                "must be at least `max_artifact_bytes`",
            ));
        }
        Ok(())
    }
}

/// ADR 0053 §7: opt-in, default-closed outbound webhook policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoCallbacksPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub allow_http_loopback: bool,
    #[serde(default = "default_callback_timeout_seconds")]
    pub timeout_seconds: u64,
    #[serde(default = "default_callback_max_attempts")]
    pub max_attempts: u32,
    #[serde(default = "default_callback_max_concurrent")]
    pub max_concurrent: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_secret_file: Option<String>,
}

fn default_callback_timeout_seconds() -> u64 {
    DEFAULT_CALLBACK_TIMEOUT_SECONDS
}
fn default_callback_max_attempts() -> u32 {
    DEFAULT_CALLBACK_MAX_ATTEMPTS
}
fn default_callback_max_concurrent() -> usize {
    DEFAULT_CALLBACK_MAX_CONCURRENT
}

impl Default for VideoCallbacksPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_hosts: Vec::new(),
            allow_http_loopback: false,
            timeout_seconds: DEFAULT_CALLBACK_TIMEOUT_SECONDS,
            max_attempts: DEFAULT_CALLBACK_MAX_ATTEMPTS,
            max_concurrent: DEFAULT_CALLBACK_MAX_CONCURRENT,
            signing_secret_file: None,
        }
    }
}

/// Closed refusal codes for ADR 0053 §7 callback URL validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackRefusal {
    Disabled,
    Disallowed(String),
}

impl CallbackRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Disabled => "video_callback_disabled",
            Self::Disallowed(_) => "video_callback_disallowed",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Disabled => {
                "outbound video completion callbacks are disabled by server policy".into()
            }
            Self::Disallowed(detail) => detail.clone(),
        }
    }
}

/// A syntactically and policy-validated callback URL ready for DNS-pinned dial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCallbackUrl {
    pub raw: String,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

/// ADR 0053 §7: validate `callback_url` before activation or dispatch.
pub fn validate_callback_url(
    raw: &str,
    policy: &VideoCallbacksPolicy,
) -> Result<ValidatedCallbackUrl, CallbackRefusal> {
    if !policy.enabled {
        return Err(CallbackRefusal::Disabled);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(char::is_control) {
        return Err(CallbackRefusal::Disallowed(
            "callback_url must be a non-empty URL of at most 2048 bytes without control characters"
                .into(),
        ));
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| CallbackRefusal::Disallowed(format!("invalid callback_url: {e}")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CallbackRefusal::Disallowed(
            "callback_url must not contain userinfo credentials".into(),
        ));
    }
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host = parsed
        .host_str()
        .ok_or_else(|| CallbackRefusal::Disallowed("callback_url must specify a host".into()))?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| CallbackRefusal::Disallowed("callback_url has no known port".into()))?;
    match scheme.as_str() {
        "https" => {}
        "http" => {
            if !policy.allow_http_loopback || !is_loopback_host_label(&host) {
                return Err(CallbackRefusal::Disallowed(
                    "callback_url requires https unless allow_http_loopback is enabled for loopback"
                        .into(),
                ));
            }
        }
        _ => {
            return Err(CallbackRefusal::Disallowed(
                "callback_url scheme must be https".into(),
            ))
        }
    }
    if policy.allowed_hosts.is_empty() {
        return Err(CallbackRefusal::Disallowed(
            "callback_url host is not in allowed_hosts (allowlist is empty)".into(),
        ));
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        validate_resolved_ip(ip, policy)?;
        if !host_matches_allowlist(&host, Some(ip), &policy.allowed_hosts) {
            return Err(CallbackRefusal::Disallowed(format!(
                "callback_url host `{host}` is not matched by video_callbacks.allowed_hosts"
            )));
        }
    } else if !host_matches_allowlist(&host, None, &policy.allowed_hosts) {
        return Err(CallbackRefusal::Disallowed(format!(
            "callback_url host `{host}` is not matched by video_callbacks.allowed_hosts"
        )));
    }
    let mut path_and_query = parsed.path().to_string();
    if let Some(q) = parsed.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }
    Ok(ValidatedCallbackUrl {
        raw: parsed.into(),
        scheme,
        host,
        port,
        path_and_query,
    })
}

/// ADR 0053 §7: validate every resolved IP address before connecting.
/// Private, loopback, link-local, metadata, multicast, and unspecified ranges
/// are denied unless explicitly matched by a CIDR entry in `allowed_hosts`
/// (or `allow_http_loopback` for loopback).
pub fn validate_resolved_ip(
    ip: IpAddr,
    policy: &VideoCallbacksPolicy,
) -> Result<(), CallbackRefusal> {
    let ip = canonical_ip(ip);
    let explicitly_allowed_cidr = policy
        .allowed_hosts
        .iter()
        .any(|entry| ip_matches_cidr(ip, entry));
    if explicitly_allowed_cidr {
        return Ok(());
    }
    if ip.is_loopback() && policy.allow_http_loopback {
        return Ok(());
    }
    if is_restricted_ip(ip) {
        return Err(CallbackRefusal::Disallowed(format!(
            "callback_url resolved to restricted IP address {ip}"
        )));
    }
    Ok(())
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

fn is_loopback_host_label(host: &str) -> bool {
    let bare = host.trim_matches(['[', ']']);
    bare == "localhost"
        || bare
            .parse::<IpAddr>()
            .is_ok_and(|ip| canonical_ip(ip).is_loopback())
}

fn is_restricted_ip(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => is_restricted_v4(v4),
        IpAddr::V6(v6) => is_restricted_v6(v6),
    }
}

fn is_restricted_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || (a == 100 && (64..=127).contains(&b)) // RFC 6598 CGNAT
        || a == 0
}

fn is_restricted_v6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_multicast()
        || ip.is_unspecified()
        || (seg0 & 0xfe00) == 0xfc00 // ULA fc00::/7
        || (seg0 & 0xffc0) == 0xfe80 // link-local fe80::/10
}

fn host_matches_allowlist(host: &str, ip: Option<IpAddr>, allowlist: &[String]) -> bool {
    let bare = host.trim_matches(['[', ']']).to_ascii_lowercase();
    for raw in allowlist {
        let entry = raw.trim().trim_end_matches('.').to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if let Some(addr) = ip {
            if ip_matches_cidr(canonical_ip(addr), &entry) {
                return true;
            }
        }
        if let Some(suffix) = entry.strip_prefix("*.") {
            if bare.len() > suffix.len() + 1
                && bare.ends_with(suffix)
                && bare.as_bytes()[bare.len() - suffix.len() - 1] == b'.'
            {
                return true;
            }
        } else if bare == entry {
            return true;
        }
    }
    false
}

fn ip_matches_cidr(ip: IpAddr, entry: &str) -> bool {
    let entry = entry.trim().trim_matches(['[', ']']);
    if let Some((net_str, prefix_str)) = entry.split_once('/') {
        let Ok(net) = net_str.parse::<IpAddr>() else {
            return false;
        };
        let Ok(prefix) = prefix_str.parse::<u32>() else {
            return false;
        };
        match (canonical_ip(ip), canonical_ip(net)) {
            (IpAddr::V4(addr), IpAddr::V4(net)) if prefix <= 32 => {
                let mask = if prefix == 0 {
                    0u32
                } else {
                    !0u32 << (32 - prefix)
                };
                (u32::from(addr) & mask) == (u32::from(net) & mask)
            }
            (IpAddr::V6(addr), IpAddr::V6(net)) if prefix <= 128 => {
                let mask = if prefix == 0 {
                    0u128
                } else {
                    !0u128 << (128 - prefix)
                };
                (u128::from(addr) & mask) == (u128::from(net) & mask)
            }
            _ => false,
        }
    } else {
        entry
            .parse::<IpAddr>()
            .is_ok_and(|exact| canonical_ip(exact) == canonical_ip(ip))
    }
}

fn invalid(path: &str, detail: impl Into<String>) -> ConfigError {
    ConfigError::new(ConfigErrorCode::UnsupportedCombination, path, detail)
}

/// ADR 0053 §1: no built-in native engine serves `api: videos` in 0.4.0.
pub fn check_engine(engine: Engine) -> Result<(), ConfigError> {
    if engine == Engine::Custom {
        return Ok(());
    }
    Err(invalid(
        "api",
        format!(
            "{CAPABILITY_MISSING}: {} has no video generation contract in this version; \
             use a custom engine whose manifest declares api: videos",
            engine.name()
        ),
    ))
}

/// ADR 0053 §1: video deployments restart instead of parking.
pub fn default_residency() -> Residency {
    Residency::RestartOnly
}

/// ADR 0053 §1: one machine, restarting instead of parking.
pub fn check_document(deployment: &Value) -> Result<(), ConfigError> {
    if deployment.get("topology").is_some_and(|v| !v.is_null()) {
        return Err(invalid(
            "topology",
            "a videos deployment runs on one machine in this version; remove `topology`",
        ));
    }
    if let Some(tier @ ("deep" | "host_backed")) =
        deployment.get("residency").and_then(Value::as_str)
    {
        return Err(invalid(
            "residency",
            format!(
                "a videos deployment restarts instead of parking, so residency `{tier}` is \
                 refused; declare `restart_only` or leave it out"
            ),
        ));
    }
    Ok(())
}

/// ADR 0053 §7: compute `sha256=<hex>` HMAC-SHA256 over `<timestamp>.<body>`
/// per RFC 2104 using the workspace `sha2` crate.
pub fn sign_callback_payload(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if secret.len() > BLOCK {
        let digest = Sha256::digest(secret);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..secret.len()].copy_from_slice(secret);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let prefix = format!("{timestamp}.");
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(prefix.as_bytes());
    inner.update(body);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    format!("sha256={}", hex::encode(outer.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_validation_refuses_when_disabled_or_disallowed() {
        let off = VideoCallbacksPolicy::default();
        assert_eq!(
            validate_callback_url("https://hooks.example.com/done", &off),
            Err(CallbackRefusal::Disabled)
        );

        let policy = VideoCallbacksPolicy {
            enabled: true,
            allowed_hosts: vec!["hooks.example.com".into(), "*.partner.test".into()],
            ..Default::default()
        };
        assert!(validate_callback_url("https://hooks.example.com/v1/cb", &policy).is_ok());
        assert!(validate_callback_url("https://api.partner.test/cb", &policy).is_ok());
        assert!(matches!(
            validate_callback_url("https://partner.test/cb", &policy),
            Err(CallbackRefusal::Disallowed(_))
        ));
        assert!(matches!(
            validate_callback_url("http://hooks.example.com/cb", &policy),
            Err(CallbackRefusal::Disallowed(_))
        ));
        assert!(matches!(
            validate_callback_url("https://user:pass@hooks.example.com/cb", &policy),
            Err(CallbackRefusal::Disallowed(_))
        ));
        assert!(matches!(
            validate_callback_url("https://169.254.169.254/latest/meta-data", &policy),
            Err(CallbackRefusal::Disallowed(_))
        ));
    }

    #[test]
    fn resolved_ip_blocks_private_and_metadata_unless_explicitly_allowed() {
        let policy = VideoCallbacksPolicy {
            enabled: true,
            allowed_hosts: vec!["hooks.example.com".into()],
            ..Default::default()
        };
        assert!(validate_resolved_ip("93.184.216.34".parse().unwrap(), &policy).is_ok());
        for blocked in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(
                validate_resolved_ip(blocked.parse().unwrap(), &policy).is_err(),
                "{blocked} should be blocked"
            );
        }

        let loopback_ok = VideoCallbacksPolicy {
            enabled: true,
            allowed_hosts: vec!["127.0.0.1".into()],
            allow_http_loopback: true,
            ..Default::default()
        };
        assert!(validate_callback_url("http://127.0.0.1:9999/hook", &loopback_ok).is_ok());
        assert!(validate_resolved_ip("127.0.0.1".parse().unwrap(), &loopback_ok).is_ok());
    }
}
