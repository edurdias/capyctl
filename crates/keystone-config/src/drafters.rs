//! Explicit, source-backed drafter catalog (ADR 0008; SPEC §§8, 10, 17).
//! Measurements describe only their exact scope, not quality approval or advice.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::{ConfigError, ConfigErrorCode, ConfigKind};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub schema_version: u32,
    pub kind: String,
    pub entries: Vec<Entry>,
    #[serde(default)]
    pub measurements: Vec<Measurement>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: String,
    pub engine: String,
    pub engine_build: String,
    pub method: String,
    pub target: Pin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drafter: Option<Pin>,
    pub lineage: Lineage,
    #[serde(default = "available")]
    pub availability: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub hf: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lineage {
    pub base: Pin,
    pub relationship: String,
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub engine_build: String,
    pub device: String,
    pub context: String,
    pub concurrency: u32,
    pub workload: String,
    pub launch_settings: Map<String, Value>,
    pub cache: String,
    pub uncertainty: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measurement {
    pub id: String,
    pub entry: String,
    pub baseline: Option<String>,
    pub scope: Scope,
    pub metrics: Metrics,
    pub source: String,
    pub quality: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metrics {
    pub decode_tps: Option<f64>,
    pub aggregate_tps: Option<f64>,
    pub ttft_s: Option<f64>,
    pub peak_memory_gib: Option<f64>,
}
fn available() -> String {
    "available".to_owned()
}

fn invalid(path: &str, detail: impl Into<String>) -> ConfigError {
    ConfigError::new(ConfigErrorCode::UnsupportedCombination, path, detail)
}

fn text(value: &str, path: &str) -> Result<(), ConfigError> {
    if value.trim().is_empty() {
        return Err(invalid(path, "must be explicitly nonempty"));
    }
    Ok(())
}

fn link(value: &str, path: &str) -> Result<(), ConfigError> {
    if crate::model_source::https_host(value).is_none() {
        return Err(invalid(path, "evidence must be an HTTPS source link"));
    }
    Ok(())
}

impl Pin {
    fn source(&self) -> Result<crate::model_source::ModelSource, ConfigError> {
        let (repo, revision) = crate::deployment_defaults::split_hf(&self.hf);
        let revision =
            revision.ok_or_else(|| invalid("hf", "requires an explicit 40-hex commit"))?;
        let source = crate::model_source::ModelSource::HuggingFace {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            files: Vec::new(),
            token_ref: None,
        };
        source.validate()?;
        Ok(source)
    }
}

/// Parse offline, using the ordinary duplicate-rejecting YAML reader first.
pub fn parse(text: &str) -> Result<Catalog, ConfigError> {
    let root = crate::parse_document(text)?;
    let catalog: Catalog = serde_json::from_value(root).map_err(|error| {
        ConfigError::new(ConfigErrorCode::SchemaVersion, "catalog", error.to_string())
    })?;
    catalog.validate()?;
    Ok(catalog)
}

impl Catalog {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.schema_version != 1 || self.kind != "drafters" {
            return Err(ConfigError::new(
                ConfigErrorCode::SchemaVersion,
                "catalog",
                "expected schema_version: 1 and kind: drafters",
            ));
        }
        let mut ids = HashSet::new();
        for entry in &self.entries {
            text(&entry.id, "entries.id")?;
            if !ids.insert(&entry.id) {
                return Err(invalid("entries.id", "duplicate entry id"));
            }
            entry.validated_deployment()?;
        }
        // SPEC T51: an available variant never hides the explicit serial option.
        for entry in self
            .entries
            .iter()
            .filter(|e| e.availability == "available")
        {
            if !self.entries.iter().any(|base| {
                base.availability == "available"
                    && base.method == "none"
                    && base.target == entry.target
                    && base.engine == entry.engine
                    && base.engine_build == entry.engine_build
            }) {
                return Err(invalid("entries", "each available target and engine build requires an available method:none entry"));
            }
        }
        let mut measurements = HashSet::new();
        for measurement in &self.measurements {
            text(&measurement.id, "measurements.id")?;
            if !measurements.insert(&measurement.id) {
                return Err(invalid("measurements.id", "duplicate measurement id"));
            }
            let entry = self
                .entries
                .iter()
                .find(|e| e.id == measurement.entry)
                .ok_or_else(|| invalid("measurements.entry", "unknown entry"))?;
            let scope = &measurement.scope;
            for value in [
                &scope.engine_build,
                &scope.device,
                &scope.context,
                &scope.workload,
                &scope.cache,
                &scope.uncertainty,
            ] {
                text(value, "measurements.scope")?;
            }
            if scope.engine_build != entry.engine_build || scope.concurrency == 0 {
                return Err(invalid(
                    "measurements.scope",
                    "build must match the entry and concurrency must be positive",
                ));
            }
            // SPEC §17: an unpaired native observation may retain its full launch.
            // It cannot supply a common baseline scope or imply a comparison.
            if entry.availability != "measured_only"
                || entry.method == "none"
                || measurement.baseline.is_some()
            {
                reject_speculation_object(&scope.launch_settings)?;
            }
            link(&measurement.source, "measurements.source")?;
            text(&measurement.quality, "measurements.quality")?;
            for value in [
                measurement.metrics.decode_tps,
                measurement.metrics.aggregate_tps,
                measurement.metrics.ttft_s,
                measurement.metrics.peak_memory_gib,
            ]
            .into_iter()
            .flatten()
            {
                if !value.is_finite() || value < 0.0 {
                    return Err(invalid(
                        "measurements.metrics",
                        "metrics must be finite and nonnegative, or null",
                    ));
                }
            }
        }
        for measurement in &self.measurements {
            if let Some(id) = &measurement.baseline {
                let baseline = self
                    .measurements
                    .iter()
                    .find(|m| &m.id == id)
                    .ok_or_else(|| invalid("measurements.baseline", "unknown explicit baseline"))?;
                let entry = self
                    .entries
                    .iter()
                    .find(|e| e.id == measurement.entry)
                    .expect("validated entry");
                let base_entry = self
                    .entries
                    .iter()
                    .find(|e| e.id == baseline.entry)
                    .expect("validated baseline entry");
                if baseline.id == measurement.id
                    || baseline.scope != measurement.scope
                    || base_entry.method != "none"
                    || base_entry.engine != entry.engine
                    || base_entry.target != entry.target
                {
                    return Err(invalid("measurements.baseline", "baseline must be a distinct no-draft measurement of the same target, engine and exact scope"));
                }
            }
        }
        Ok(())
    }

    /// Return an ordinary strict-expanded deployment, never selecting an entry.
    pub fn deployment(&self, entry: &str) -> Result<Value, ConfigError> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == entry)
            .ok_or_else(|| invalid("entry", "unknown catalog entry"))?;
        if entry.availability != "available" {
            return Err(invalid(
                "entry.availability",
                entry
                    .unavailable_reason
                    .as_deref()
                    .unwrap_or("measured-only entry"),
            ));
        }
        entry.validated_deployment()
    }

    /// SPEC §10: report evidence only; missing baselines remain unknown.
    pub fn comparisons(&self, scope: Option<&Scope>) -> Value {
        Value::Array(
            self.measurements
                .iter()
                .filter(|m| scope.is_none_or(|s| s == &m.scope))
                .map(|m| {
                    let baseline = m
                        .baseline
                        .as_ref()
                        .and_then(|id| self.measurements.iter().find(|b| &b.id == id));
                    let entry = self.entries.iter().find(|entry| entry.id == m.entry);
                    let baseline_entry = baseline
                        .and_then(|b| self.entries.iter().find(|entry| entry.id == b.entry));
                    // SPEC §17 / T51: speculation is the only launch difference
                    // allowed to support a performance comparison. Argument
                    // acceptance is approval, not a launch setting.
                    let reason = entry
                        .zip(baseline_entry)
                        .and_then(|(entry, base)| launch_difference(entry, base));
                    let pair = baseline.filter(|_| reason.is_none()).and_then(|b| {
                        m.metrics
                            .decode_tps
                            .zip(b.metrics.decode_tps)
                            .map(|(a, b)| ("decode_tps", a, b))
                            .or_else(|| {
                                m.metrics
                                    .aggregate_tps
                                    .zip(b.metrics.aggregate_tps)
                                    .map(|(a, b)| ("aggregate_tps", a, b))
                            })
                    });
                    let outcome = match pair {
                        Some((_, a, b)) if a > b => "faster",
                        Some((_, a, b)) if a < b => "slower",
                        Some(_) => "equal",
                        None => "unknown",
                    };
                    json!({"id": m.id, "entry": m.entry, "baseline": m.baseline,
                "scope": m.scope, "metrics": m.metrics, "metric": pair.map(|p| p.0),
                "outcome": outcome, "reason": reason, "source": m.source,
                "target": entry.map(|e| &e.target),
                "drafter": entry.and_then(|e| e.drafter.as_ref()),
                "engine": entry.map(|e| &e.engine),
                "engine_build": entry.map(|e| &e.engine_build),
                "method": entry.map(|e| &e.method),
                "entry_launch_settings": entry.and_then(|e| e.deployment.as_ref())
                    .and_then(|deployment| deployment.get("engine_config")),
                "availability": entry.map(|e| &e.availability),
                "unavailable_reason": entry.and_then(|e| e.unavailable_reason.as_ref()),
                "lineage_evidence": entry.map(|e| &e.lineage.evidence),
                "baseline_lineage_evidence": baseline_entry.map(|e| &e.lineage.evidence),
                "baseline_source": baseline.map(|b| &b.source),
                "quality": m.quality, "baseline_quality": baseline.map(|b| &b.quality),
                "quality_disclaimer": "Performance is not quality approval or a recommendation."})
                })
                .collect(),
        )
    }
}

/// SPEC §17: compare all non-speculative launch settings; acceptance is policy,
/// not an engine setting. Keep borrowed config values rather than cloning them.
fn launch_difference(entry: &Entry, base: &Entry) -> Option<&'static str> {
    fn config(entry: &Entry) -> impl Iterator<Item = (&String, &Value)> {
        entry
            .deployment
            .as_ref()
            .and_then(|deployment| deployment.get("engine_config"))
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(key, _)| !matches!(key.as_str(), "extra_args" | "accept_extra_args"))
    }
    fn options(entry: &Entry) -> Vec<crate::engine_policy::ParsedOption> {
        let args: Vec<String> = entry
            .deployment
            .as_ref()
            .and_then(|deployment| deployment.pointer("/engine_config/extra_args"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        crate::engine_policy::parse_options(&args).expect("validated catalog arguments")
    }
    if !config(entry).eq(config(base)) {
        return Some("baseline engine_config differs");
    }
    let args = options(entry);
    let base_args = options(base);
    let common = |option: &&crate::engine_policy::ParsedOption| {
        !speculation_word(&option.name) && option.name != "--enable-linear-replayssm-spec"
    };
    if !args
        .iter()
        .filter(common)
        .eq(base_args.iter().filter(common))
    {
        return Some("baseline non-speculative extra_args differ");
    }
    None
}

fn speculation_word(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    [
        "draft",
        "speculat",
        "eagle",
        "dflash",
        "mtp",
        "lilicorr",
        "replayssm-spec",
        "solospec",
        "dllm",
    ]
    .iter()
    .any(|word| value.contains(word))
}

fn reject_speculation_object(object: &Map<String, Value>) -> Result<(), ConfigError> {
    for (key, value) in object {
        if speculation_word(key) {
            return Err(invalid(
                "scope.launch_settings",
                "speculation settings belong to entry deployments",
            ));
        }
        reject_speculation_settings(value)?;
    }
    Ok(())
}

fn reject_speculation_settings(value: &Value) -> Result<(), ConfigError> {
    match value {
        Value::Object(object) => reject_speculation_object(object)?,
        Value::Array(values) => {
            for value in values {
                reject_speculation_settings(value)?;
            }
        }
        Value::String(value) if value.starts_with('-') && speculation_word(value) => {
            return Err(invalid(
                "scope.launch_settings",
                "speculation arguments are not common launch settings",
            ));
        }
        _ => {}
    }
    Ok(())
}

impl Entry {
    fn validated_deployment(&self) -> Result<Value, ConfigError> {
        use crate::engine_policy::Engine;
        let engine = match self.engine.as_str() {
            "vllm" => Engine::Vllm,
            "sglang" => Engine::Sglang,
            "tensorfold" => Engine::Tensorfold,
            "llamacpp" => Engine::Llamacpp,
            "custom" if self.availability == "measured_only" => Engine::Custom,
            _ => return Err(invalid("entry.engine", "unsupported catalog engine")),
        };
        let supported = match self.engine.as_str() {
            "vllm" => matches!(
                self.method.as_str(),
                "none" | "dflash" | "eagle3" | "mtp" | "draft-model" | "dspark"
            ),
            "sglang" => matches!(
                self.method.as_str(),
                "none" | "dflash" | "eagle3" | "mtp" | "draft-model"
            ),
            "tensorfold" => matches!(self.method.as_str(), "none" | "dflash" | "mtp"),
            // ADR 0029 §8: external GGUF drafters are measured-only.
            "llamacpp" => {
                matches!(
                    self.method.as_str(),
                    "none" | "mtp" | "draft-model" | "lilicorr"
                ) || (self.availability == "measured_only" && self.method == "eagle3")
            }
            // SPEC §17: native custom observations are evidence, not adapter support.
            "custom" => {
                self.availability == "measured_only"
                    && matches!(self.method.as_str(), "none" | "dflash" | "solospec")
            }
            _ => false,
        };
        if !supported {
            return Err(invalid(
                "entry.method",
                "method is not supported by this engine's declared-source adapter",
            ));
        }
        text(&self.engine_build, "entry.engine_build")?;
        self.target.source()?;
        self.lineage.base.source()?;
        if self.lineage.evidence.is_empty() {
            return Err(invalid(
                "entry.lineage.evidence",
                "published lineage evidence is required; lineage is never inferred",
            ));
        }
        for source in &self.lineage.evidence {
            link(source, "entry.lineage.evidence")?;
        }
        let external = matches!(
            self.method.as_str(),
            "dflash" | "eagle3" | "lilicorr" | "draft-model" | "dspark" | "solospec"
        ) || (self.method == "mtp" && self.drafter.is_some());
        if external != self.drafter.is_some() {
            return Err(invalid(
                "entry.drafter",
                "external methods require a drafter; none and builtin MTP forbid one",
            ));
        }
        let relationship = self.lineage.relationship.as_str();
        if (external && !matches!(relationship, "trained_for" | "distilled_from"))
            || (!external
                && relationship
                    != if self.method == "none" {
                        "none"
                    } else {
                        "builtin"
                    })
        {
            return Err(invalid(
                "entry.lineage.relationship",
                "relationship must explicitly agree with method",
            ));
        }
        if !external && self.lineage.base != self.target {
            return Err(invalid(
                "entry.lineage.base",
                "builtin and no-draft lineage base must be the target",
            ));
        }
        if let Some(pin) = &self.drafter {
            pin.source()?;
        }
        match self.availability.as_str() {
            "measured_only" => {
                text(
                    self.unavailable_reason.as_deref().unwrap_or(""),
                    "entry.unavailable_reason",
                )?;
                if self.deployment.is_some() {
                    return Err(invalid(
                        "entry.deployment",
                        "measured-only entries must omit deployment",
                    ));
                }
                return Ok(Value::Null);
            }
            "available" if self.unavailable_reason.is_none() => {}
            _ => {
                return Err(invalid(
                    "entry.availability",
                    "expected available without reason, or measured_only with reason",
                ))
            }
        }
        let raw = self
            .deployment
            .as_ref()
            .ok_or_else(|| invalid("entry.deployment", "available entries require a deployment"))?;
        if raw
            .get("engine")
            .and_then(Value::as_str)
            .or_else(|| raw.get("runtime_profile").and_then(Value::as_str))
            != Some(self.engine.as_str())
        {
            return Err(invalid(
                "entry.deployment.engine",
                "deployment engine must match catalog engine",
            ));
        }
        if (self.method == "none" && raw.get("speculation").and_then(Value::as_str) != Some("off"))
            || (self.method != "none" && raw.get("speculation").is_some())
        {
            return Err(invalid(
                "entry.deployment.speculation",
                "none requires speculation: off; other methods must omit it",
            ));
        }
        let deployment = crate::parse_strict_value(ConfigKind::Deployment, raw.clone())?;
        // ADR 0008: only the two declared pins may provide model bytes.
        let expected = self.target.source()?;
        if deployment.pointer("/model/source")
            != Some(&serde_json::to_value(expected).expect("serializable source"))
        {
            return Err(invalid(
                "entry.deployment.model",
                "deployment source must exactly match target pin",
            ));
        }
        if deployment.pointer("/model/path").is_some() {
            return Err(invalid(
                "entry.deployment.model.path",
                "catalog deployments cannot name undeclared local model paths",
            ));
        }
        match &self.drafter {
            Some(pin) => {
                if deployment.pointer("/model/draft")
                    != Some(&serde_json::to_value(pin.source()?).expect("serializable source"))
                {
                    return Err(invalid(
                        "entry.deployment.model.draft",
                        "deployment drafter source must exactly match drafter pin",
                    ));
                }
            }
            None if deployment.pointer("/model/draft").is_some() => {
                return Err(invalid(
                    "entry.deployment.model.draft",
                    "undeclared drafter",
                ))
            }
            None => {}
        }
        let args: Vec<String> = deployment
            .pointer("/engine_config/extra_args")
            .and_then(Value::as_array)
            .map(|args| {
                args.iter()
                    .map(|value| {
                        value.as_str().map(str::to_owned).ok_or_else(|| {
                            invalid(
                                "entry.deployment.engine_config.extra_args",
                                "arguments must be strings",
                            )
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        if !args.is_empty()
            && deployment.pointer("/engine_config/accept_extra_args") != Some(&Value::Bool(true))
        {
            return Err(invalid(
                "entry.deployment.engine_config.accept_extra_args",
                "extra arguments require explicit acceptance",
            ));
        }
        let options = crate::engine_policy::parse_options(&args)
            .map_err(|e| invalid("entry.deployment.engine_config", e.to_string()))?;
        let mut method = None;
        for option in &options {
            let name = crate::engine_policy::normalize_option_name(&option.name);
            if (name == "--speculative-config" && self.engine != "vllm")
                || (name == "--speculative-algorithm" && self.engine != "sglang")
                || (name == "--spec-type" && self.engine != "llamacpp")
                || (self.method == "none" && speculation_word(&name))
            {
                return Err(invalid(
                    "entry.method",
                    "method option does not match engine or explicit no-draft entry",
                ));
            }
            match name.as_str() {
                "--speculative-config" => {
                    let config_value: Value =
                        serde_json::from_str(option.value.as_deref().unwrap_or("")).map_err(
                            |_| invalid("entry.method", "speculative config must be a JSON object"),
                        )?;
                    let config = config_value.as_object().ok_or_else(|| {
                        invalid("entry.method", "speculative config must be an object")
                    })?;
                    for key in config.keys() {
                        if key == "model"
                            || !crate::engine_policy::SPECULATIVE_CONFIG_KEYS
                                .contains(&key.as_str())
                            || config[key].is_array()
                            || config[key].is_object()
                            || config[key].is_null()
                        {
                            return Err(invalid("entry.method", "speculative config contains undeclared source or unsupported tuning"));
                        }
                    }
                    if method.is_some() {
                        return Err(invalid("entry.method", "duplicate method selector"));
                    }
                    method = config
                        .get("method")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                "--speculative-algorithm" | "--spec-type" => {
                    if method.is_some() {
                        return Err(invalid("entry.method", "duplicate method selector"));
                    }
                    method = option.value.clone();
                }
                _ => {
                    if !matches!(
                        name.as_str(),
                        "--num-speculative-tokens"
                            | "--speculative-num-steps"
                            | "--speculative-eagle-topk"
                            | "--speculative-num-draft-tokens"
                            | "--speculative-accept-threshold-single"
                            | "--speculative-accept-threshold-acc"
                            | "--draft-max"
                            | "--draft-min"
                            | "--draft-p-min"
                            | "--max-model-len"
                            | "--max-num-seqs"
                            | "--max-num-batched-tokens"
                            | "--chunked-prefill-size"
                            | "--disable-cuda-graph"
                            | "--enforce-eager"
                            | "--enable-prefix-caching"
                            | "--disable-radix-cache"
                            | "--attention-backend"
                            | "--moe-runner-backend"
                            | "--swa-full-tokens-ratio"
                            | "--cuda-graph-max-bs-decode"
                            | "--mamba-ssm-dtype"
                            | "--num-continuous-decode-steps"
                            | "--enable-torch-compile"
                            | "--torch-compile-max-bs"
                            | "--max-mamba-cache-size"
                            | "--prefill-decode-interval"
                            | "--enable-linear-replayssm-spec"
                            | "--moe-backend"
                            | "--mamba-ssm-cache-dtype"
                            | "--no-enable-prefix-caching"
                            | "--async-scheduling"
                            | "--cuda-graph-sizes"
                            | "--max-prefill-tokens"
                            | "--speculative-draft-model-quantization"
                            | "--speculative-dflash-block-size"
                            | "--max-cudagraph-capture-size"
                            | "--flash-attn"
                            | "--jinja"
                            | "--reasoning-format"
                    ) {
                        return Err(invalid("entry.deployment.engine_config.extra_args", "model sources and paths must be declared, not passed in method options"));
                    }
                }
            }
        }
        if external {
            crate::engine_policy::declared_draft_admitted(engine, &args)
                .map_err(|e| invalid("entry.method", e))?;
        }
        let selected = method.as_deref().map(str::to_ascii_lowercase);
        let matches = match (self.engine.as_str(), self.method.as_str()) {
            (_, "none") => selected.is_none(),
            ("tensorfold", "dflash" | "mtp") => selected.is_none(),
            ("llamacpp", "mtp") => selected.as_deref() == Some("draft-mtp"),
            ("llamacpp", "draft-model") => selected.as_deref() == Some("draft-simple"),
            ("llamacpp", "lilicorr") => selected.as_deref() == Some("draft-lilicorr"),
            ("llamacpp", "eagle3") => selected.as_deref() == Some("draft-eagle3"),
            ("sglang", "mtp") => {
                matches!(selected.as_deref(), Some("nextn" | "mtp"))
                    || (self.drafter.is_none() && selected.as_deref() == Some("eagle"))
            }
            ("vllm", "draft-model") => selected.as_deref() == Some("draft_model"),
            ("sglang", "draft-model") => selected.as_deref() == Some("draft"),
            (_, method) => selected.as_deref() == Some(method),
        };
        if !matches {
            return Err(invalid(
                "entry.method",
                "deployment method selector must match catalog method",
            ));
        }
        Ok(deployment)
    }
}

#[cfg(test)]
mod tests {
    // T51: all tests below exercise the explicit catalog acceptance contract.
    use super::*;

    fn fixture() -> Value {
        let pin = json!({"hf": format!("example/target@{}", "a".repeat(40))});
        let draft = json!({"hf": format!("example/drafter@{}", "b".repeat(40))});
        let scope = json!({"engine_build":"1.0 source commit abc", "device":"one test GPU",
            "context":"eight short prompts", "concurrency":1, "workload":"fixed chat prompts",
            "launch_settings":{}, "cache":"unknown", "uncertainty":"not reported"});
        json!({"schema_version":1,"kind":"drafters","entries":[
            {"id":"serial","engine":"vllm","engine_build":"1.0 source commit abc","method":"none",
             "target":pin,"lineage":{"base":pin,"relationship":"none","evidence":["https://example.org/model"]},
             "deployment":{"name":"serial","engine":"vllm","speculation":"off","model":pin}},
            {"id":"draft","engine":"vllm","engine_build":"1.0 source commit abc","method":"dflash",
             "target":pin,"drafter":draft,
             "lineage":{"base":pin,"relationship":"trained_for","evidence":["https://example.org/drafter"]},
             "deployment":{"name":"draft","engine":"vllm","model":{"hf":pin["hf"],"draft":draft},
                "engine_config":{"accept_extra_args":true,"extra_args":["--speculative-config","{\"method\":\"dflash\",\"num_speculative_tokens\":4}"]}}}
        ],"measurements":[
            {"id":"base","entry":"serial","scope":scope,"metrics":{"decode_tps":50.0},"source":"https://example.org/results#base","quality":"not assessed"},
            {"id":"draft-result","entry":"draft","baseline":"base","scope":scope,"metrics":{"decode_tps":40.0},"source":"https://example.org/results#draft","quality":"not assessed"}
        ]})
    }

    fn load(value: Value) -> Result<Catalog, ConfigError> {
        parse(&value.to_string())
    }

    // T51: custom measurements do not grant a new ordinary adapter contract.
    #[test]
    fn custom_entries_are_evidence_only() {
        let mut value = fixture();
        for entry in value["entries"].as_array_mut().unwrap() {
            entry["engine"] = json!("custom");
            entry["availability"] = json!("measured_only");
            entry["unavailable_reason"] =
                json!("Native manifest is not ordinary deployment intent");
            entry.as_object_mut().unwrap().remove("deployment");
        }
        let catalog = load(value.clone()).unwrap();
        assert_eq!(catalog.comparisons(None)[1]["outcome"], "slower");
        assert!(catalog.deployment("draft").is_err());
        let mut native = value.clone();
        native["measurements"][1]["scope"]["launch_settings"] =
            json!({"argv": ["--speculative-config", "{\"method\":\"dflash\"}"]});
        assert!(load(native.clone()).is_err());
        native["measurements"][1]
            .as_object_mut()
            .unwrap()
            .remove("baseline");
        assert_eq!(
            load(native).unwrap().comparisons(None)[1]["outcome"],
            "unknown"
        );
        value["entries"][0]["availability"] = json!("available");
        assert!(load(value).is_err());
    }

    // T03/T15: duplicate and unknown keys never disappear during decoding.
    #[test]
    fn strict_catalog_fields() {
        assert_eq!(
            parse("schema_version: 1\nschema_version: 1\n")
                .unwrap_err()
                .code,
            ConfigErrorCode::DuplicateKey
        );
        let mut value = fixture();
        value["entries"][0]["surprise"] = json!(true);
        assert!(load(value).is_err());
    }

    // T15/T16: no floating revisions, guessed lineage or source substitution.
    #[test]
    fn rejects_bad_pins_and_inferred_lineage() {
        for pin in [
            "example/target@main",
            "example/target",
            "example/target@1234",
            "example/target@zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            "bad@@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            let mut value = fixture();
            value["entries"][0]["target"]["hf"] = json!(pin);
            assert!(load(value).is_err(), "{pin}");
        }
        for path in ["/entries/1/lineage", "/entries/1/lineage/evidence"] {
            let mut value = fixture();
            *value.pointer_mut(path).unwrap() = Value::Null;
            assert!(load(value).is_err());
        }
        let mut value = fixture();
        value["entries"][1]["deployment"]["model"]["draft"] = value["entries"][1]["target"].clone();
        assert!(load(value).is_err());
    }

    // T16/T21: method arguments cannot introduce undeclared downloads.
    #[test]
    fn rejects_wrong_engine_method_and_hidden_sources() {
        for config in ["{\"method\":\"eagle3\",\"num_speculative_tokens\":4}",
            "{\"method\":\"dflash\",\"num_speculative_tokens\":4,\"max_model_len\":8192}",
            "{\"method\":\"dflash\",\"num_speculative_tokens\":4,\"model\":\"example/other\"}",
            "{\"method\":\"dflash\",\"num_speculative_tokens\":4,\"draft_model_config\":{\"model\":\"example/other\"}}"] {
            let mut value = fixture();
            value["entries"][1]["deployment"]["engine_config"]["extra_args"][1] = json!(config);
            assert!(load(value).is_err());
        }
        let mut value = fixture();
        value["entries"][1]["deployment"]["engine"] = json!("sglang");
        assert!(load(value).is_err());
        let mut value = fixture();
        value["entries"][1]["deployment"]["engine_config"]["extra_args"] = json!([
            "--speculative-config",
            "{\"method\":\"dflash\",\"num_speculative_tokens\":4}",
            "--spec-draft-model",
            "example/other"
        ]);
        assert!(load(value).is_err());
    }

    // T16: measured throughput is not a recommendation or quality approval.
    #[test]
    fn comparisons_preserve_slower_unknown_and_exact_scope() {
        let catalog = load(fixture()).unwrap();
        assert_eq!(catalog.comparisons(None)[1]["outcome"], "slower");
        assert_eq!(catalog.comparisons(None)[0]["outcome"], "unknown");
        assert_eq!(
            catalog.comparisons(None)[1]["baseline_source"],
            "https://example.org/results#base"
        );
        assert!(catalog.comparisons(None)[1]["quality_disclaimer"]
            .as_str()
            .unwrap()
            .contains("not quality approval"));
        let mut scope = catalog.measurements[0].scope.clone();
        scope.context = "different prompts".into();
        assert_eq!(catalog.comparisons(Some(&scope)), json!([]));
        let mut value = fixture();
        value["measurements"][1]
            .as_object_mut()
            .unwrap()
            .remove("baseline");
        assert_eq!(
            load(value).unwrap().comparisons(None)[1]["outcome"],
            "unknown"
        );
    }

    // T15/T16: baseline identity is explicit and every scope field matters.
    #[test]
    fn rejects_invalid_baselines() {
        for change in ["context", "cache", "uncertainty", "device", "workload"] {
            let mut value = fixture();
            value["measurements"][1]["scope"][change] = json!("different");
            assert!(load(value).is_err());
        }
        let mut value = fixture();
        value["measurements"][1]["baseline"] = json!("missing");
        assert!(load(value).is_err());
    }

    // T51: different argument approvals do not change an otherwise equal launch.
    #[test]
    fn comparisons_ignore_argument_acceptance() {
        let mut value = fixture();
        value["entries"][0]["deployment"]["engine_config"] = json!({"accept_extra_args":false});
        value["entries"][1]["deployment"]["engine_config"]["accept_extra_args"] = json!(true);
        let comparisons = load(value).unwrap().comparisons(None);
        assert_eq!(comparisons[1]["outcome"], "slower");
        assert!(comparisons[1]["reason"].is_null());
    }

    // T51: only speculation may differ between paired launch recipes.
    #[test]
    fn comparisons_require_equal_non_speculative_launch_settings() {
        let mut value = fixture();
        for entry in value["entries"].as_array_mut().unwrap() {
            entry["deployment"]["engine_config"]["memory"] = json!({"kv_cache":"4GiB"});
            entry["deployment"]["engine_config"]["accept_extra_args"] = json!(true);
        }
        value["entries"][0]["deployment"]["engine_config"]["extra_args"] =
            json!(["--max-num-seqs", "4"]);
        value["entries"][1]["deployment"]["engine_config"]["extra_args"]
            .as_array_mut()
            .unwrap()
            .extend([json!("--max-num-seqs"), json!("4")]);
        assert_eq!(
            load(value.clone()).unwrap().comparisons(None)[1]["outcome"],
            "slower"
        );
        let mut config_mismatch = value.clone();
        config_mismatch["entries"][1]["deployment"]["engine_config"]["memory"]["kv_cache"] =
            json!("8GiB");
        let comparisons = load(config_mismatch).unwrap().comparisons(None);
        assert_eq!(comparisons[1]["outcome"], "unknown");
        assert_eq!(comparisons[1]["reason"], "baseline engine_config differs");
        value["entries"][0]["deployment"]["engine_config"]["extra_args"] =
            json!(["--max-num-seqs", "8"]);
        let comparisons = load(value).unwrap().comparisons(None);
        assert_eq!(comparisons[1]["outcome"], "unknown");
        assert_eq!(
            comparisons[1]["reason"],
            "baseline non-speculative extra_args differ"
        );
    }

    // T51: method, target and engine mismatches each invalidate pairing.
    #[test]
    fn rejects_each_baseline_identity_mismatch() {
        for change in ["method", "target", "engine"] {
            let mut value = fixture();
            let base = &mut value["entries"][0];
            base["availability"] = json!("measured_only");
            base["unavailable_reason"] = json!("measurement only");
            base.as_object_mut().unwrap().remove("deployment");
            let draft = &mut value["entries"][1];
            draft["availability"] = json!("measured_only");
            draft["unavailable_reason"] = json!("measurement only");
            draft.as_object_mut().unwrap().remove("deployment");
            match change {
                "method" => {
                    value["entries"][0]["method"] = json!("mtp");
                    value["entries"][0]["lineage"]["relationship"] = json!("builtin");
                }
                "target" => {
                    let target = json!({"hf":format!("example/other@{}", "c".repeat(40))});
                    value["entries"][0]["target"] = target.clone();
                    value["entries"][0]["lineage"]["base"] = target;
                }
                "engine" => value["entries"][0]["engine"] = json!("sglang"),
                _ => unreachable!(),
            }
            let error = load(value).unwrap_err();
            assert_eq!(error.path, "measurements.baseline", "{change}: {error}");
            assert!(error
                .to_string()
                .contains("same target, engine and exact scope"));
        }
        let mut value = fixture();
        value["measurements"][1]["scope"]["engine_build"] = json!("different build");
        let error = load(value).unwrap_err();
        assert_eq!(error.path, "measurements.scope");
        assert!(error.to_string().contains("build must match the entry"));
    }

    // T16: unavailable evidence remains visible but cannot generate deployments.
    #[test]
    fn measured_only_is_not_deployable() {
        let mut value = fixture();
        let entry = &mut value["entries"][1];
        entry["availability"] = json!("measured_only");
        entry["unavailable_reason"] = json!("adapter cannot declare these model bytes");
        entry.as_object_mut().unwrap().remove("deployment");
        let catalog = load(value.clone()).unwrap();
        assert!(catalog.deployment("draft").is_err());
        assert_eq!(catalog.comparisons(None)[1]["outcome"], "slower");
        value["entries"][1]["unavailable_reason"] = json!("");
        assert!(load(value).is_err());
    }

    // T51: no automatic pairing and no draft-only available catalog.
    #[test]
    fn requires_explicit_serial_option() {
        let mut value = fixture();
        value["entries"].as_array_mut().unwrap().remove(0);
        value["measurements"] = json!([]);
        assert!(load(value).is_err());
    }

    // T51: ordinary declared-source methods include external MTP and DSpark.
    #[test]
    fn admits_existing_declared_source_methods() {
        for (method, selector) in [
            ("mtp", "mtp"),
            ("dspark", "dspark"),
            ("draft-model", "draft_model"),
        ] {
            let mut value = fixture();
            value["entries"][1]["method"] = json!(method);
            value["entries"][1]["deployment"]["engine_config"]["extra_args"][1] = json!(format!(
                "{{\"method\":\"{selector}\",\"num_speculative_tokens\":4}}"
            ));
            assert!(load(value).unwrap().deployment("draft").is_ok());
        }
    }

    // T51: SGLang uses EAGLE to run builtin MTP heads without external weights.
    #[test]
    fn admits_sglang_builtin_mtp_and_declared_quantization() {
        let mut value = fixture();
        value["measurements"] = json!([]);
        for entry in value["entries"].as_array_mut().unwrap() {
            entry["engine"] = json!("sglang");
            entry["deployment"]["engine"] = json!("sglang");
        }
        let entry = &mut value["entries"][1];
        entry["method"] = json!("mtp");
        entry.as_object_mut().unwrap().remove("drafter");
        entry["lineage"]["relationship"] = json!("builtin");
        entry["deployment"]["model"]
            .as_object_mut()
            .unwrap()
            .remove("draft");
        entry["deployment"]["engine_config"]["extra_args"] =
            json!(["--speculative-algorithm", "EAGLE"]);
        assert!(load(value.clone()).unwrap().deployment("draft").is_ok());
        let entry = &mut value["entries"][1];
        entry["method"] = json!("eagle3");
        entry["drafter"] = json!({"hf":format!("example/drafter@{}", "b".repeat(40))});
        entry["lineage"]["relationship"] = json!("trained_for");
        entry["deployment"]["model"]["draft"] = entry["drafter"].clone();
        entry["deployment"]["engine_config"]["extra_args"] = json!([
            "--speculative-algorithm",
            "EAGLE3",
            "--speculative-draft-model-quantization",
            "unquant"
        ]);
        assert!(load(value).unwrap().deployment("draft").is_ok());
    }

    // T51: throughput direction and missing metrics are descriptive only.
    #[test]
    fn reports_faster_equal_and_unknown_metrics() {
        for (rate, expected) in [(60.0, "faster"), (50.0, "equal")] {
            let mut value = fixture();
            value["measurements"][1]["metrics"]["decode_tps"] = json!(rate);
            assert_eq!(
                load(value).unwrap().comparisons(None)[1]["outcome"],
                expected
            );
        }
        let mut value = fixture();
        value["measurements"][1]["metrics"] = json!({});
        assert_eq!(
            load(value).unwrap().comparisons(None)[1]["outcome"],
            "unknown"
        );
        let mut value = fixture();
        value["measurements"][0]["metrics"] = json!({"aggregate_tps":50.0});
        value["measurements"][1]["metrics"] = json!({"aggregate_tps":40.0});
        assert_eq!(
            load(value).unwrap().comparisons(None)[1]["outcome"],
            "slower"
        );
    }

    // T51/T21: target substitution and speculation-bearing common scopes fail.
    #[test]
    fn rejects_target_substitution_and_speculative_scope() {
        let mut value = fixture();
        value["entries"][1]["deployment"]["model"]["hf"] =
            json!(format!("example/other@{}", "a".repeat(40)));
        assert!(load(value).is_err());
        let mut value = fixture();
        value["measurements"][0]["scope"]["launch_settings"] =
            json!({"args":["--speculative-config","{}"]});
        assert!(load(value).is_err());
    }

    #[test]
    fn admits_llamacpp_external_drafter_selectors_and_rejects_invalid_names() {
        for (catalog_method, valid_spec_type, invalid_spec_type) in [
            ("draft-model", "draft-simple", "draft-model"),
            ("lilicorr", "draft-lilicorr", "lilicorr"),
        ] {
            let mut value = fixture();
            value["measurements"] = json!([]);
            for entry in value["entries"].as_array_mut().unwrap() {
                entry["engine"] = json!("llamacpp");
                entry["deployment"]["engine"] = json!("llamacpp");
            }
            let entry = &mut value["entries"][1];
            entry["method"] = json!(catalog_method);
            entry["deployment"]["engine_config"] = json!({
                "llamacpp": {"draft_gguf_file": "draft-Q8_0.gguf"},
                "accept_extra_args": true,
                "extra_args": ["--spec-type", valid_spec_type],
            });
            assert!(
                load(value.clone()).unwrap().deployment("draft").is_ok(),
                "{catalog_method} with --spec-type {valid_spec_type} must be admitted"
            );

            value["entries"][1]["deployment"]["engine_config"]["extra_args"] =
                json!(["--spec-type", invalid_spec_type]);
            let err = load(value).unwrap_err();
            assert_eq!(err.path, "entry.method");
        }
    }

    #[test]
    fn admits_custom_measured_only_solospec_and_rejects_available() {
        let mut value = fixture();
        value["measurements"] = json!([]);
        let base = &mut value["entries"][0];
        base["engine"] = json!("custom");
        base["availability"] = json!("measured_only");
        base["unavailable_reason"] = json!("custom runtime evidence only");
        base.as_object_mut().unwrap().remove("deployment");

        let entry = &mut value["entries"][1];
        entry["engine"] = json!("custom");
        entry["method"] = json!("solospec");
        entry["availability"] = json!("measured_only");
        entry["unavailable_reason"] = json!("patched custom runtime, batch-1 only");
        entry.as_object_mut().unwrap().remove("deployment");

        let catalog = load(value.clone()).unwrap();
        assert!(catalog.deployment("draft").is_err());

        // Must reject solospec on built-in sglang or when marked available.
        let mut available = value.clone();
        available["entries"][1]["engine"] = json!("sglang");
        available["entries"][1]["availability"] = json!("available");
        available["entries"][1]
            .as_object_mut()
            .unwrap()
            .remove("unavailable_reason");
        assert!(load(available).is_err());

        // Must reject solospec without an external drafter artifact.
        let mut no_drafter = value.clone();
        no_drafter["entries"][1]
            .as_object_mut()
            .unwrap()
            .remove("drafter");
        assert!(load(no_drafter).is_err());

        // Speculation words block solospec/dllm flags from common scope.
        let mut bad_scope = fixture();
        bad_scope["measurements"][0]["scope"]["launch_settings"] =
            json!({"args": ["--dllm-algorithm", "LinearSpec"]});
        assert!(load(bad_scope).is_err());
    }
}
