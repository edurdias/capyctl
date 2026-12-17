//! Deterministic lifecycle state for the Fake engine: persisted effects,
//! cleanup and parked status.
use keystone_adapters::traits::{RuntimeAction, RuntimeCommand, RuntimeError};
use keystone_domain::completion::{EffectObservation, Milestone, ProcessIdentity};

#[derive(Clone, Copy, Debug)]
pub enum FakeFault {
    WrongProbeOutput,
    LostProbeReply,
    FailedProbe,
    MissingProbeFinish,
}

#[derive(Debug, Default)]
pub(crate) struct LifecycleState {
    pub(crate) fault: Option<FakeFault>,
    binding: Option<(String, String)>,
    deployment: Option<String>,
    members: Vec<ProcessIdentity>,
    allocations: bool,
    weights: bool,
    cache: bool,
    quiesced: bool,
    unknown_work: bool,
    work_sequence: u64,
    request_attempts: u64,
    control_attempts: u64,
    alive: bool,
    /// The identities an Initialize reports instead of the fixed fabricated
    /// pair, when a test gives the Fake real processes to stand for its group.
    /// Such a Fake also follows the embedded vLLM residency contract: Park
    /// without a prior Drain, and a readiness Probe after a wake.
    pub(crate) members_override: Option<Vec<ProcessIdentity>>,
    /// ADR 0030 §3: a decision model's `/v1/systemone` response, set by the
    /// Fake before each step; its ordinary Initialize is then proven ready by
    /// the fixed decision probe instead of a chat answer.
    pub(crate) decisions: Option<serde_json::Value>,
    /// Decision probes the last step sent, collected by the Fake.
    pub(crate) decision_probes: u64,
    /// ADR 0036 §5: an embedding model's answer to the fixed embedding probe,
    /// as bytes, set by the Fake before each step; its ordinary Initialize
    /// and wake are then proven ready by that answer alone.
    pub(crate) embeddings: Option<Vec<u8>>,
    /// Embedding probes the last step sent, collected by the Fake.
    pub(crate) embedding_probes: u64,
    /// ADR 0041 §4: the declared types and raw answer used for every fresh probe.
    pub(crate) extractions: Option<(
        Vec<keystone_config::extractions::FieldType>,
        serde_json::Value,
    )>,
    pub(crate) extraction_probes: u64,
}

/// ADR 0036 §5: the fixed embedding probe's answer, judged as the real
/// adapters judge it.
fn embedding_ready(answer: &[u8]) -> Option<keystone_adapters::embedding_probe::EmbeddingAnswer> {
    let response = serde_json::from_slice(answer).ok()?;
    keystone_adapters::embedding_probe::answer(&response).ok()
}
impl LifecycleState {
    pub(crate) fn cleanup(
        &mut self,
        binding: &str,
        incarnation: &str,
        identities: &[ProcessIdentity],
        terminate: bool,
        observed_at_ms: i64,
    ) -> Result<keystone_domain::completion::CleanupEvidence, RuntimeError> {
        if observed_at_ms < 0 {
            return Err(RuntimeError::StaleRevision);
        }
        self.cleanup_with_clock(binding, incarnation, identities, terminate, &|| {
            Ok(observed_at_ms)
        })
    }

    pub(crate) fn cleanup_with_clock(
        &mut self,
        binding: &str,
        incarnation: &str,
        identities: &[ProcessIdentity],
        terminate: bool,
        clock: &(dyn Fn() -> Result<i64, RuntimeError> + Send + Sync),
    ) -> Result<keystone_domain::completion::CleanupEvidence, RuntimeError> {
        let mut expected = identities.to_vec();
        expected.sort();
        let mut actual = self.members.clone();
        actual.sort();
        if self
            .binding
            .as_ref()
            .is_none_or(|(b, i)| b != binding || i != incarnation)
            || actual.len() != 2
            || expected != actual
        {
            return Err(RuntimeError::StaleRevision);
        }
        if terminate {
            self.control_attempts += 1;
            self.alive = false;
            self.allocations = false;
            self.weights = false;
            self.cache = false;
            self.unknown_work = false;
        }
        if self.alive {
            return Err(RuntimeError::Uncertain(
                "owned Fake members remain alive".into(),
            ));
        }
        let observed_at_ms = clock()?;
        if observed_at_ms < 0 {
            return Err(RuntimeError::Uncertain(
                "cleanup observation clock is negative".into(),
            ));
        }
        Ok(keystone_domain::completion::CleanupEvidence {
            binding_id: binding.into(),
            incarnation: incarnation.into(),
            identities: actual,
            observed_at_ms,
            receipt: "fake-lifecycle-v1:verified-api-and-worker-gone".into(),
        })
    }
    pub(crate) fn activity(&self) -> (u64, u64, u64) {
        (
            self.request_attempts,
            self.control_attempts,
            self.work_sequence,
        )
    }
    pub(crate) fn members(
        &self,
        context: &keystone_domain::completion::StepExecutionContext,
    ) -> Result<Vec<ProcessIdentity>, RuntimeError> {
        let keystone_domain::completion::ExecutionIdentities::Retained(expected) =
            &context.identities
        else {
            return Err(RuntimeError::Unsupported);
        };
        let mut expected = expected.clone();
        expected.sort();
        let mut actual = self.members.clone();
        actual.sort();
        if self.binding.as_ref() != Some(&(context.binding_id.clone(), context.incarnation.clone()))
            || !self.alive
            || self.deployment.as_deref() != Some(context.token.deployment_id.as_str())
            || expected != actual
            || actual.len() != 2
        {
            return Err(RuntimeError::StaleRevision);
        }
        Ok(actual)
    }
    pub(crate) fn parked_status(
        &self,
        c: &keystone_domain::completion::StepExecutionContext,
    ) -> Result<keystone_domain::completion::ParkedStatusObservation, RuntimeError> {
        let before = self.activity();
        let identities = self.members(c)?;
        Ok(keystone_domain::completion::ParkedStatusObservation {
            token: c.token.clone(),
            binding_id: c.binding_id.clone(),
            incarnation: c.incarnation.clone(),
            identities,
            observed_at_ms: c.issued_at_ms,
            receipt: format!("fake-lifecycle-v1:parked-status:{}", c.token.step_id),
            allocations: self.allocations,
            weights: self.weights,
            cache: self.cache,
            quiesced: self.quiesced,
            unknown_work: self.unknown_work,
            activity_before: before,
            activity_after: self.activity(),
        })
    }
    pub(crate) fn forward(
        &mut self,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, keystone_adapters::traits::AdapterError> {
        self.request_attempts += 1;
        if !self.allocations || !self.weights || !self.cache {
            return Err(keystone_adapters::traits::AdapterError::PolicyDenied);
        }
        let model = format!(
            "candidate-{}",
            self.deployment
                .as_deref()
                .ok_or(keystone_adapters::traits::AdapterError::UnsupportedCombination)?
        );
        let content = match body["messages"][0]["content"].as_str() {
            Some("Repeat exactly: KEYSTONE_READY_13") => "KEYSTONE_READY_13",
            Some("Repeat exactly: KEYSTONE_ALPHA_71") => "KEYSTONE_ALPHA_71",
            Some("Repeat exactly: KEYSTONE_BETA_29") => "KEYSTONE_BETA_29",
            _ => return Err(keystone_adapters::traits::AdapterError::PolicyDenied),
        };
        let expected = serde_json::json!({"model":model,"messages":[{"role":"user","content":format!("Repeat exactly: {content}")}],"temperature":0,"max_tokens":16,"stream":false});
        if body != &expected {
            return Err(keystone_adapters::traits::AdapterError::PolicyDenied);
        }
        self.quiesced = false;
        self.work_sequence += 1;
        match self.fault {
            Some(FakeFault::LostProbeReply) => {
                self.unknown_work = true;
                return Err(keystone_adapters::traits::AdapterError::Uncertain(
                    "lifecycle probe reply lost".into(),
                ));
            }
            Some(FakeFault::FailedProbe) => {
                return Err(keystone_adapters::traits::AdapterError::PolicyDenied);
            }
            _ => {}
        }
        let content = if matches!(self.fault, Some(FakeFault::WrongProbeOutput)) {
            "wrong output"
        } else {
            content
        };
        let mut response = serde_json::json!({"model":model,"choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]});
        if matches!(self.fault, Some(FakeFault::MissingProbeFinish)) {
            response["choices"][0]
                .as_object_mut()
                .unwrap()
                .remove("finish_reason");
        }
        Ok(response)
    }
    pub(crate) fn stream(
        &mut self,
        body: &serde_json::Value,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<keystone_adapters::traits::StreamEnded, keystone_adapters::traits::AdapterError>
    {
        if body["stream"] != true {
            return Err(keystone_adapters::traits::AdapterError::PolicyDenied);
        }
        let mut nonstream = body.clone();
        nonstream["stream"] = serde_json::json!(false);
        let response = self.forward(&nonstream)?;
        let content = response["choices"][0]["message"]["content"]
            .as_str()
            .unwrap();
        let model = &response["model"];
        let (first, last) = content.split_at(content.len() / 2);
        for text in [first, last] {
            let raw=serde_json::json!({"model":model,"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}).to_string();
            on_chunk(raw);
        }
        on_chunk(serde_json::json!({"model":model,"choices":[{"index":0,"delta":{},"finish_reason":response["choices"][0]["finish_reason"]}]}).to_string());
        Ok(keystone_adapters::traits::StreamEnded::Completed)
    }
    #[cfg(test)]
    pub(crate) fn execute(
        &mut self,
        command: &RuntimeCommand,
    ) -> Result<EffectObservation, RuntimeError> {
        self.execute_with_clock(command, None)
    }

    pub(crate) fn execute_with_clock(
        &mut self,
        command: &RuntimeCommand,
        clock: Option<&(dyn Fn() -> Result<i64, RuntimeError> + Send + Sync)>,
    ) -> Result<EffectObservation, RuntimeError> {
        let c = &command.context;
        // Ordinary cold initialization explicitly includes a model-usability
        // probe. Retained child effects keep their separate probe protocol.
        // This dispatch shape recognizes scope; catalog authority stays in Store.
        //
        // Scope is read from what the command is, not from any identity string.
        // A retained child effect acts on identities it retains and names no
        // completion target; only an ordinary cold Initialize owns the launch
        // and is asked to land on Ready. A restart-only deployment still
        // carries a declared identity and is still an ordinary initialize.
        let ordinary = command.action == RuntimeAction::Initialize
            && matches!(
                c.identities,
                keystone_domain::completion::ExecutionIdentities::OwnedLaunch
            )
            && c.completion_target.as_ref().is_some_and(|p| {
                p.phase == keystone_domain::resources::ResourcePhase::Ready
                    && keystone_domain::resources::validate_footprint(p).is_ok()
            });
        if (c.completion_target.is_some() && !ordinary)
            || c.grant_id.is_none()
            || c.issued_at_ms >= c.deadline_ms
        {
            return Err(RuntimeError::Unsupported);
        }
        if command.action != RuntimeAction::Initialize {
            self.members(c)?;
        }
        self.control_attempts += 1;
        if let Some((binding, incarnation)) = &self.binding {
            if binding != &c.binding_id || incarnation != &c.incarnation {
                return Err(RuntimeError::StaleRevision);
            }
        } else if command.action != RuntimeAction::Initialize {
            return Err(RuntimeError::Missing);
        }
        let mut facts = match command.action {
            RuntimeAction::Initialize if self.binding.is_none() => {
                // Spec §4: an Initialize carries the frozen launch the deployment
                // was admitted against. The Fake starts no process, so it reads
                // nothing out of those settings and accepts whichever family they
                // name; a command carrying none is still refused, because the
                // coordinator would then be arming a binding with no plan behind it.
                if c.launch_settings.is_none() {
                    return Err(RuntimeError::Unsupported);
                }
                self.binding = Some((c.binding_id.clone(), c.incarnation.clone()));
                self.deployment = Some(c.token.deployment_id.clone());
                self.members = self.members_override.clone().unwrap_or_else(|| {
                    vec![
                        ProcessIdentity {
                            role: "api".into(),
                            pid: 71,
                            boot_id: "fake-lifecycle-boot".into(),
                            start_ticks: 100,
                        },
                        ProcessIdentity {
                            role: "worker-0".into(),
                            pid: 72,
                            boot_id: "fake-lifecycle-boot".into(),
                            start_ticks: 101,
                        },
                    ]
                });
                self.allocations = true;
                self.alive = true;
                self.weights = true;
                self.cache = true;
                vec![
                    Milestone::AllocationsRestored,
                    Milestone::WeightsUsable,
                    Milestone::CacheValid,
                ]
            }
            RuntimeAction::Drain if self.allocations && !self.unknown_work => {
                self.quiesced = true;
                vec![Milestone::Quiesced]
            }
            // By default a Park needs a prior Drain, which the coordinator never
            // sends, so the Fake refuses it (tests rely on that refusal). A Fake
            // given real members follows the vLLM adapter instead: its Park is
            // sleep with nothing drained first, since the router drains before
            // the coordinator parks. Work the Fake cannot account for still
            // refuses it.
            RuntimeAction::Park
                if (self.quiesced || self.members_override.is_some())
                    && self.allocations
                    && !self.unknown_work =>
            {
                self.allocations = false;
                self.weights = false;
                self.cache = false;
                vec![Milestone::MemoryReleased]
            }
            RuntimeAction::Restore if !self.allocations => {
                self.allocations = true;
                self.quiesced = false;
                vec![Milestone::AllocationsRestored]
            }
            RuntimeAction::ReloadWeights if self.allocations && !self.weights => {
                self.weights = true;
                vec![Milestone::WeightsUsable]
            }
            RuntimeAction::InvalidateCache if self.allocations && self.weights && !self.cache => {
                self.cache = true;
                vec![Milestone::CacheValid]
            }
            // SPEC §6.1: after a wake the model is usable only once it answers a
            // completion, as the vLLM adapter's Probe step proves it.
            RuntimeAction::Probe
                if self.members_override.is_some()
                    && self.allocations
                    && self.weights
                    && self.cache =>
            {
                // ADR 0036 §5: an embedding model answers the fixed embedding.
                if let Some((declared, answer)) = &self.extractions {
                    // ADR 0041 §4: a wake never falls back to a chat completion.
                    self.extraction_probes += 1;
                    let request = keystone_adapters::extraction_probe::request(
                        "fake",
                        declared,
                        &keystone_config::extractions::InputKind::ALL,
                    );
                    keystone_adapters::extraction_request::validate_extraction_request(
                        &request,
                        declared,
                        &keystone_config::extractions::InputKind::ALL,
                    )
                    .map_err(|e| RuntimeError::Uncertain(e.to_string()))?;
                    keystone_adapters::extraction_probe::well_formed(answer, declared)
                        .map_err(RuntimeError::Uncertain)?;
                } else if let Some(answer) = &self.embeddings {
                    self.embedding_probes += 1;
                    embedding_ready(answer).ok_or_else(|| {
                        RuntimeError::Uncertain("Fake wake embedding probe failed".into())
                    })?;
                // ADR 0030 §3: a decision model answers the fixed decision.
                } else if let Some(response) = &self.decisions {
                    self.decision_probes += 1;
                    keystone_adapters::decision_probe::answer(response).map_err(|_| {
                        RuntimeError::Uncertain("Fake wake decision probe failed".into())
                    })?;
                } else {
                    let model = format!("candidate-{}", c.token.deployment_id);
                    let body = serde_json::json!({"model":model,"messages":[{"role":"user","content":"Repeat exactly: KEYSTONE_READY_13"}],"temperature":0,"max_tokens":16,"stream":false});
                    let result = self.forward(&body).map_err(|_| {
                        RuntimeError::Uncertain("Fake wake readiness probe failed".into())
                    })?;
                    if result["choices"][0]["message"]["content"] != "KEYSTONE_READY_13" {
                        return Err(RuntimeError::Uncertain(
                            "Fake wake readiness probe failed".into(),
                        ));
                    }
                }
                vec![Milestone::ModelUsable]
            }
            _ => return Err(RuntimeError::Unsupported),
        };
        let mut extraction_probe = None;
        if ordinary {
            let model = format!("candidate-{}", c.token.deployment_id);
            if let Some((declared, answer)) = &self.extractions {
                // ADR 0041 §4: Initialize must prove the declared extraction types.
                self.extraction_probes += 1;
                self.work_sequence += 1;
                let request = keystone_adapters::extraction_probe::request(
                    &model,
                    declared,
                    &keystone_config::extractions::InputKind::ALL,
                );
                keystone_adapters::extraction_request::validate_extraction_request(
                    &request,
                    declared,
                    &keystone_config::extractions::InputKind::ALL,
                )
                .map_err(|e| RuntimeError::Uncertain(e.to_string()))?;
                let answer = keystone_adapters::extraction_probe::well_formed(answer, declared)
                    .map_err(RuntimeError::Uncertain)?;
                extraction_probe = Some(
                    keystone_adapters::extraction_probe::evidence(&answer)
                        .map_err(RuntimeError::Uncertain)?,
                );
            } else if let Some(answer) = &self.embeddings {
                // ADR 0036 §5, SPEC §6.1: an embedding model is ready only on
                // a complete, well-formed answer to the fixed embedding; it
                // is never sent a chat probe.
                self.embedding_probes += 1;
                self.work_sequence += 1;
                embedding_ready(answer).ok_or_else(|| {
                    RuntimeError::Uncertain("ordinary Fake embedding probe failed".into())
                })?;
            } else if let Some(response) = &self.decisions {
                // ADR 0030 §3, SPEC §6.1: a decision model is ready only on a
                // complete, well-formed answer to the fixed decision; it is
                // never sent a chat probe.
                self.decision_probes += 1;
                self.work_sequence += 1;
                keystone_adapters::decision_probe::answer(response).map_err(|_| {
                    RuntimeError::Uncertain("ordinary Fake decision probe failed".into())
                })?;
            } else {
                let body = serde_json::json!({"model":model,"messages":[{"role":"user","content":"Repeat exactly: KEYSTONE_READY_13"}],"temperature":0,"max_tokens":16,"stream":false});
                let result = self.forward(&body).map_err(|_| {
                    RuntimeError::Uncertain("ordinary Fake readiness probe failed".into())
                })?;
                if result["model"] != model
                    || result["choices"][0]["message"]["content"] != "KEYSTONE_READY_13"
                    || result["choices"][0]["finish_reason"] != "stop"
                {
                    return Err(RuntimeError::Uncertain(
                        "ordinary Fake readiness probe failed".into(),
                    ));
                }
            }
            facts.push(Milestone::ModelUsable);
        }
        let observed_at_ms = match clock {
            Some(clock) => clock()?,
            None => c.issued_at_ms,
        };
        if observed_at_ms < c.issued_at_ms || observed_at_ms >= c.deadline_ms {
            return Err(RuntimeError::Uncertain(
                "Fake observation clock outside accepted deadline".into(),
            ));
        }
        Ok(EffectObservation {
            token: c.token.clone(),
            binding_id: c.binding_id.clone(),
            incarnation: c.incarnation.clone(),
            identities: self.members.clone(),
            observed_at_ms,
            receipt: format!("fake-lifecycle-v1:{:?}:{}", command.action, c.token.step_id),
            facts,
            kernel_builds: Vec::new(),
            extraction_probe,
            cache_salt_supported: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keystone_adapters::traits::RuntimeAction;
    use keystone_domain::completion::{
        ExecutionIdentities, Milestone, StepExecutionContext, TransitionToken,
    };
    fn command(action: RuntimeAction, step: &str) -> RuntimeCommand {
        RuntimeCommand {
            action,
            context: StepExecutionContext {
                token: TransitionToken {
                    deployment_id: "deployment".into(),
                    revision: 1,
                    generation: 1,
                    operation_id: "operation".into(),
                    step_id: step.into(),
                },
                binding_id: "binding".into(),
                incarnation: "incarnation".into(),
                issued_at_ms: 1200,
                deadline_ms: 400000,
                identities: ExecutionIdentities::OwnedLaunch,
                completion_target: None,
                grant_id: Some("grant".into()),
                launch_settings: Some(crate::vllm_launch_settings()),
            },
        }
    }
    // T50
    #[tokio::test]
    async fn extraction_readiness_uses_only_the_declared_subset_and_rejects_bad_answers() {
        use crate::FakeEngine;
        use keystone_adapters::traits::{ChatForward, EngineAdapter};
        use keystone_config::extractions::FieldType;
        use keystone_domain::resources::{Allocation, PhaseFootprint, ResourcePhase};
        let response = serde_json::json!({"model":"fake","answers":{
            "amount_paid":{"type":"number","guess":649.0,"value":649.0,
                "p_null":0.01,"confidence":0.99}
        }});
        let engine = FakeEngine::with_lifecycle()
            .with_extractions(vec![FieldType::Number], response.clone());
        let mut c = command(RuntimeAction::Initialize, "extraction");
        c.context.completion_target = Some(PhaseFootprint {
            phase: ResourcePhase::Ready,
            allocations: vec![Allocation {
                domain: "unified".into(),
                bytes: 8,
                host_kv_bytes: 1,
            }],
            devices: vec![],
        });
        assert!(engine
            .execute_persisted(&c)
            .await
            .unwrap()
            .facts
            .contains(&Milestone::ModelUsable));
        assert_eq!(engine.extraction_requests(), 1);
        assert_eq!(engine.chat_requests(), 0);
        assert_eq!(engine.decision_requests(), 0);
        assert_eq!(engine.embedding_requests(), 0);
        let canary = engine
            .wake_canary(&c.context, 16, std::time::Duration::from_secs(1))
            .await
            .unwrap();
        assert!(matches!(canary.answer,
            keystone_adapters::completion_probe::CanaryEvidence::Extraction(answer)
                if answer.declared == vec![FieldType::Number]));
        assert_eq!(engine.extraction_requests(), 2);
        for bad in [
            serde_json::json!({"answers":{}}),
            serde_json::json!({"answers":{"amount_paid":{"type":"number","guess":1.234,
                "value":1.234,"p_null":0.0,"confidence":1.0}}}),
        ] {
            let engine =
                FakeEngine::with_lifecycle().with_extractions(vec![FieldType::Number], bad);
            assert!(matches!(
                engine.execute_persisted(&c).await,
                Err(RuntimeError::Uncertain(_))
            ));
            assert_eq!(engine.extraction_requests(), 1);
            assert_eq!(engine.chat_requests(), 0);
        }
        let body = keystone_adapters::extraction_probe::request(
            "fake",
            &[FieldType::Text],
            &keystone_config::extractions::InputKind::ALL,
        );
        assert!(engine.forward_extraction(&body.into()).await.is_err());
        assert_eq!(engine.extraction_requests(), 2);
    }

    // T50
    #[test]
    fn extraction_restore_probe_is_fresh_and_never_uses_chat() {
        use keystone_config::extractions::FieldType;
        let members = vec![
            ProcessIdentity {
                role: "api".into(),
                pid: 81,
                boot_id: "boot".into(),
                start_ticks: 1,
            },
            ProcessIdentity {
                role: "worker-0".into(),
                pid: 82,
                boot_id: "boot".into(),
                start_ticks: 2,
            },
        ];
        let mut state = LifecycleState {
            members_override: Some(members.clone()),
            extractions: Some((
                vec![FieldType::Number],
                serde_json::json!({"answers":{
                    "amount_paid":{"type":"number","guess":12,"value":null,
                        "p_null":0.9,"confidence":0.5}
                }}),
            )),
            ..Default::default()
        };
        state
            .execute(&command(RuntimeAction::Initialize, "launch"))
            .unwrap();
        let mut action = command(RuntimeAction::Park, "park");
        action.context.identities = ExecutionIdentities::Retained(members);
        state.execute(&action).unwrap();
        for step in [
            RuntimeAction::Restore,
            RuntimeAction::ReloadWeights,
            RuntimeAction::InvalidateCache,
            RuntimeAction::Probe,
        ] {
            action.action = step;
            state.execute(&action).unwrap();
        }
        assert_eq!(state.extraction_probes, 1);
        state.extractions.as_mut().unwrap().1 = serde_json::json!({"answers":{}});
        assert!(state.execute(&action).is_err());
        assert_eq!(state.extraction_probes, 2);
        assert_eq!(state.decision_probes, 0);
        assert_eq!(state.embedding_probes, 0);
    }

    #[test]
    fn ordinary_initialize_proves_ready_with_real_fake_probe() {
        use keystone_domain::resources::{Allocation, PhaseFootprint, ResourcePhase};
        let mut c = command(RuntimeAction::Initialize, "ordinary");
        c.context.completion_target = Some(PhaseFootprint {
            phase: ResourcePhase::Ready,
            allocations: vec![Allocation {
                domain: "unified".into(),
                bytes: 8,
                host_kv_bytes: 1,
            }],
            devices: vec![],
        });
        let mut state = LifecycleState::default();
        let result = state.execute(&c).unwrap();
        assert_eq!(
            result.facts,
            vec![
                Milestone::AllocationsRestored,
                Milestone::WeightsUsable,
                Milestone::CacheValid,
                Milestone::ModelUsable
            ]
        );
        assert_eq!(state.activity(), (1, 1, 1));
        assert!(state.execute(&c).is_err());
        for fault in [
            FakeFault::WrongProbeOutput,
            FakeFault::LostProbeReply,
            FakeFault::FailedProbe,
            FakeFault::MissingProbeFinish,
        ] {
            let mut state = LifecycleState {
                fault: Some(fault),
                ..Default::default()
            };
            assert!(state.execute(&c).is_err());
            assert!(state.allocations);
            assert!(state.alive);
        }
    }

    /// ADR 0036 §5 (T47): an embedding Fake's ordinary Initialize and wake
    /// are proven ready only by the fixed embedding probe, never by chat.
    #[tokio::test]
    async fn an_embedding_fake_is_ready_and_awake_on_the_embedding_probe_alone() {
        use crate::{EmbeddingFault, FakeEmbeddings, FakeEngine};
        use keystone_adapters::traits::EngineAdapter;
        use keystone_domain::resources::{Allocation, PhaseFootprint, ResourcePhase};
        let mut c = command(RuntimeAction::Initialize, "ordinary");
        c.context.completion_target = Some(PhaseFootprint {
            phase: ResourcePhase::Ready,
            allocations: vec![Allocation {
                domain: "unified".into(),
                bytes: 8,
                host_kv_bytes: 1,
            }],
            devices: vec![],
        });
        let engine = FakeEngine::with_lifecycle().with_embeddings();
        let result = engine.execute_persisted(&c).await.unwrap();
        assert!(result.facts.contains(&Milestone::ModelUsable));
        assert_eq!(engine.embedding_requests(), 1);
        assert_eq!(engine.chat_requests(), 0);
        for fault in [EmbeddingFault::WrongCount, EmbeddingFault::CutShort] {
            let engine = FakeEngine::with_lifecycle();
            engine.set_embeddings(FakeEmbeddings {
                fault: Some(fault),
                ..Default::default()
            });
            assert!(matches!(
                engine.execute_persisted(&c).await,
                Err(RuntimeError::Uncertain(_))
            ));
            assert_eq!(engine.chat_requests(), 0);
        }
        // The wake Probe after a residency restore.
        let answer = |script: FakeEmbeddings| {
            Some(script.answer(&keystone_adapters::embedding_probe::request("fake")))
        };
        let members = vec![
            ProcessIdentity {
                role: "api".into(),
                pid: 81,
                boot_id: "boot".into(),
                start_ticks: 1,
            },
            ProcessIdentity {
                role: "worker-0".into(),
                pid: 82,
                boot_id: "boot".into(),
                start_ticks: 2,
            },
        ];
        let mut state = LifecycleState {
            members_override: Some(members.clone()),
            embeddings: answer(FakeEmbeddings::default()),
            ..Default::default()
        };
        state
            .execute(&command(RuntimeAction::Initialize, "launch"))
            .unwrap();
        let mut probe = command(RuntimeAction::Probe, "probe");
        probe.context.identities = ExecutionIdentities::Retained(members);
        assert_eq!(
            state.execute(&probe).unwrap().facts,
            vec![Milestone::ModelUsable]
        );
        assert_eq!(state.embedding_probes, 1);
        state.embeddings = answer(FakeEmbeddings {
            fault: Some(EmbeddingFault::CutShort),
            ..Default::default()
        });
        assert!(state.execute(&probe).is_err());
        assert_eq!(state.embedding_probes, 2);
    }

    /// Scope is read from the command, not from any identity string. A candidate
    /// child effect acts on identities it retains and names no completion target,
    /// so it keeps its own probe protocol and never takes the ordinary path.
    #[test]
    fn a_child_effect_is_not_an_ordinary_initialize() {
        let c = command(RuntimeAction::Initialize, "child");
        let mut state = LifecycleState::default();
        let result = state.execute(&c).unwrap();
        assert!(
            !result.facts.contains(&Milestone::ModelUsable),
            "no completion target means no ordinary readiness probe"
        );
    }

    #[tokio::test]
    async fn cleanup_samples_its_own_observation_clock_after_control() {
        use crate::FakeEngine;
        use keystone_adapters::traits::EngineAdapter;
        use std::sync::{
            atomic::{AtomicI64, Ordering},
            Arc,
        };
        let now = Arc::new(AtomicI64::new(1300));
        let clock = now.clone();
        let engine =
            FakeEngine::with_lifecycle_clock(Arc::new(move || Ok(clock.load(Ordering::SeqCst))));
        let c = command(RuntimeAction::Initialize, "initialize");
        let initialized = engine.execute_persisted(&c).await.unwrap();
        let activity = engine.lifecycle_activity().unwrap();
        assert!(
            engine
                .lifecycle_cleanup_mode_observed(
                    &initialized.binding_id,
                    &initialized.incarnation,
                    &initialized.identities,
                    false
                )
                .is_err(),
            "inspection must not terminate live Fake members"
        );
        assert_eq!(engine.lifecycle_activity().unwrap(), activity);
        now.store(1700, Ordering::SeqCst);
        let gone = engine
            .lifecycle_cleanup_observed(
                &initialized.binding_id,
                &initialized.incarnation,
                &initialized.identities,
            )
            .unwrap();
        assert_eq!(gone.observed_at_ms, 1700);
        assert_eq!(gone.identities, initialized.identities);
        now.store(1800, Ordering::SeqCst);
        let inspected = engine
            .lifecycle_cleanup_mode_observed(
                &initialized.binding_id,
                &initialized.incarnation,
                &initialized.identities,
                false,
            )
            .unwrap();
        assert_eq!(inspected.observed_at_ms, 1800);
        assert_eq!(inspected.identities, initialized.identities);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let failed = FakeEngine::with_lifecycle_clock(Arc::new(move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(1300)
            } else {
                Err(RuntimeError::Uncertain("cleanup clock unavailable".into()))
            }
        }));
        let identities = failed.execute_persisted(&c).await.unwrap().identities;
        assert!(failed
            .lifecycle_cleanup_observed(&c.context.binding_id, &c.context.incarnation, &identities)
            .is_err());
        // Failure to timestamp is after the control: read-only inspection sees
        // those exact members gone without another terminate operation.
        assert!(failed
            .lifecycle_cleanup(
                &c.context.binding_id,
                &c.context.incarnation,
                &identities,
                false,
                1700
            )
            .is_ok());
    }

    #[tokio::test]
    async fn service_clock_timestamps_actual_fake_effect_and_failure_is_uncertain() {
        use crate::FakeEngine;
        use keystone_adapters::traits::EngineAdapter;
        use std::sync::Arc;
        let c = command(RuntimeAction::Initialize, "initialize");
        let engine = FakeEngine::with_lifecycle_clock(Arc::new(|| Ok(1300)));
        let result = engine.execute_persisted(&c).await.unwrap();
        assert_eq!(result.observed_at_ms, 1300);
        assert_ne!(result.observed_at_ms, c.context.issued_at_ms);
        assert!(!result.identities.is_empty());
        for now in [1199, 400000] {
            let engine = FakeEngine::with_lifecycle_clock(Arc::new(move || Ok(now)));
            assert!(matches!(
                engine.execute_persisted(&c).await,
                Err(RuntimeError::Uncertain(_))
            ));
            assert!(engine.execute_persisted(&c).await.is_err());
        }
        let engine = FakeEngine::with_lifecycle_clock(Arc::new(|| {
            Err(RuntimeError::Uncertain("clock unavailable".into()))
        }));
        assert!(matches!(
            engine.execute_persisted(&c).await,
            Err(RuntimeError::Uncertain(_))
        ));
    }

    #[test]
    fn persisted_fake_restore_does_not_reload_invalidate_or_probe() {
        let mut state = LifecycleState::default();
        let initialized = state
            .execute(&command(RuntimeAction::Initialize, "initialize"))
            .unwrap();
        assert_eq!(
            initialized.facts,
            vec![
                Milestone::AllocationsRestored,
                Milestone::WeightsUsable,
                Milestone::CacheValid
            ]
        );
        assert_eq!(initialized.identities.len(), 2);
        let warm_command = |action, step| {
            let mut c = command(action, step);
            c.context.identities = ExecutionIdentities::Retained(initialized.identities.clone());
            c.context.launch_settings = None;
            c
        };
        state
            .execute(&warm_command(RuntimeAction::Drain, "drain"))
            .unwrap();
        state.unknown_work = true;
        assert!(state
            .execute(&warm_command(RuntimeAction::Park, "unknown-work"))
            .is_err());
        state.unknown_work = false;
        state
            .execute(&warm_command(RuntimeAction::Park, "park"))
            .unwrap();
        let restored = state
            .execute(&warm_command(RuntimeAction::Restore, "restore"))
            .unwrap();
        assert_eq!(restored.facts, vec![Milestone::AllocationsRestored]);
        assert!(state
            .execute(&warm_command(
                RuntimeAction::InvalidateCache,
                "invalidate-too-early"
            ))
            .is_err());
        assert_eq!(
            state
                .execute(&warm_command(RuntimeAction::ReloadWeights, "reload"))
                .unwrap()
                .facts,
            vec![Milestone::WeightsUsable]
        );
        assert_eq!(
            state
                .execute(&warm_command(RuntimeAction::InvalidateCache, "invalidate"))
                .unwrap()
                .facts,
            vec![Milestone::CacheValid]
        );
        assert!(matches!(
            state.execute(&command(RuntimeAction::Probe, "probe")),
            Err(RuntimeError::Unsupported)
        ));
    }
}
