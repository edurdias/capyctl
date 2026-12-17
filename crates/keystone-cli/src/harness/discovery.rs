use super::{error, Result};
use crate::{client::RoleClient, inference_keys, local_role};
use reqwest::{Method, Url};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    time::Duration,
};

pub struct Role {
    pub api: RoleClient,
    pub endpoint: String,
    pub store_id: String,
    pub keys: Vec<Value>,
    pub keyed: bool,
    pub snapshot: Value,
}
impl Role {
    pub async fn resolve(state: &Path, config: Option<&Path>) -> Result<Self> {
        let target = local_role::resolve(state, config)?;
        let api = RoleClient::at(target.endpoint, target.token)?;
        // The authenticated named-key route both proves administrator access
        // and returns the existing ADR 0017 unsupported error on an old role.
        let mut list = api.request(Method::GET, inference_keys::ROOT, None).await?;
        let keys = list["keys"]
            .as_array_mut()
            .map(std::mem::take)
            .ok_or_else(|| error("internal", "The role did not return its named keys."))?;
        let listener = api
            .request(Method::GET, "/inference-listener", None)
            .await?;
        let invalid = || {
            error(
                "internal",
                "Invalid inference listener reported by the local role.",
            )
        };
        let listener = &listener["inference_listener"];
        let mut addr: SocketAddr = listener["bind"]
            .as_str()
            .and_then(keystone_config::standalone::inference_address)
            .ok_or_else(invalid)?;
        if addr.ip().is_unspecified() {
            addr.set_ip(if addr.is_ipv4() {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            });
        }
        let keyed = listener["authenticated"].as_bool().ok_or_else(invalid)?;
        let snapshot = api.request(Method::GET, "/snapshot", None).await?;
        // Migration 7 creates event_meta.incarnation once; normal restarts,
        // reservations and event appends retain it. Recreating the store or
        // rotating its incarnation after restore must not transfer ownership.
        let store_id = snapshot["cursor"]
            .as_str()
            .and_then(|cursor| cursor.split_once(':'))
            .filter(|(id, seq)| ulid::Ulid::from_string(id).is_ok() && seq.parse::<u64>().is_ok())
            .map(|(id, _)| id.to_owned())
            .ok_or_else(|| error("internal", "The role did not identify its store."))?;
        Ok(Self {
            api,
            endpoint: format!("http://{addr}/v1"),
            store_id,
            keys,
            keyed,
            snapshot,
        })
    }
}
pub fn endpoint(raw: &str) -> Result<String> {
    let fail = || {
        error(
            "invalid_config",
            "Use an HTTP or HTTPS endpoint ending in /v1 without credentials, query or fragment.",
        )
    };
    let url = Url::parse(raw).map_err(|_| fail())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.path().ends_with("/v1")
    {
        return Err(fail());
    }
    Ok(url.into())
}
#[derive(Default)]
pub struct Models {
    pub entries: Vec<Value>,
    pub info: Vec<Value>,
}
pub async fn models(endpoint: &str, key: Option<&str>, snapshot: Option<&Value>) -> Result<Models> {
    let fail = || {
        error(
            "internal",
            "Model discovery failed: expected a bounded /v1/models response within 15 seconds.",
        )
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| fail())?;
    let mut req = client.get(format!("{endpoint}/models"));
    if let Some(key) = key {
        req = req.bearer_auth(key);
    }
    let mut response = req.send().await.map_err(|_| fail())?;
    if matches!(response.status().as_u16(), 401 | 403) {
        return Err(error(
            "unauthorized",
            "Model discovery refused the inference key.",
        ));
    }
    if !response.status().is_success() {
        return Err(fail());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| fail())? {
        if chunk.len() > super::storage::LIMIT - bytes.len() {
            return Err(fail());
        }
        bytes.extend_from_slice(&chunk);
    }
    let root: Value = serde_json::from_slice(&bytes).map_err(|_| fail())?;
    let mut ids = BTreeSet::new();
    for item in root["data"].as_array().ok_or_else(fail)? {
        let id = item["id"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .ok_or_else(fail)?;
        if let Some(meta) = item.get("keystone") {
            let object = meta.as_object().ok_or_else(fail)?;
            if let Some(api) = object.get("api") {
                if api.as_str().ok_or_else(fail)? != "chat" {
                    continue;
                }
            }
        }
        if !ids.insert(id) {
            return Err(fail());
        }
    }
    if ids.is_empty() {
        return Err(error(
            "harness_no_chat_models",
            "No chat routes are visible. Deploy a chat model and try again.",
        ));
    }
    let mut deployments = BTreeMap::new();
    let mut routes = BTreeMap::new();
    if let Some(s) = snapshot {
        for d in s["deployments"].as_array().into_iter().flatten() {
            if let Some(id) = d["id"].as_str() {
                deployments.insert(id, d);
            }
        }
        for r in s["routes"].as_array().into_iter().flatten() {
            if let (Some(route), Some(id)) = (r["route"].as_str(), r["deployment_id"].as_str()) {
                routes
                    .entry(route)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(id));
            }
        }
    }
    let mut result = Models::default();
    for id in ids {
        let mut model = json!({"id":id});
        let mut info = model.clone();
        if let Some(d) = routes
            .get(id)
            .copied()
            .flatten()
            .and_then(|k| deployments.get(k))
        {
            if let Some(ctx) = d["context"]["tokens"].as_u64().filter(|n| *n > 0) {
                model["contextWindow"] = ctx.into();
                model["maxTokens"] = (ctx / 2).min(16384).into();
            }
            info["deployment_id"] = d["id"].clone();
            info["state"] = d["observed_state"].clone();
            info["activation"] = d["activation"].clone();
        }
        info["context_window"] = model["contextWindow"].clone();
        info["client_budget"] = model["maxTokens"].clone();
        result.entries.push(model);
        result.info.push(info);
    }
    Ok(result)
}
