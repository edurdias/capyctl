// SPEC §10 (issue #223): an engine's answer as the engine sent it.
pub mod answer;
// ADR 0028 §9 (decided 2026-10-06): the completion probe's request forms.
pub mod completion_probe;
// ADR 0031: custom engines, started from a host-approved manifest.
pub mod custom;
// ADR 0030 §3: the fixed decision probe of a decisions deployment.
pub mod decision_probe;
mod embedding_answer;
pub mod embedding_probe;
pub mod embedding_request;
pub mod engine_env;
// ADR 0041 §§3–5: extraction requests and readiness evidence.
pub mod extraction_probe;
pub mod extraction_request;
// SPEC §13.3 / T21: engine logs redacted as written, read back as a bounded tail.
pub mod engine_log;
// Owner decision 2026-10-22: the engines' own usage reporting, off unless
// the host allows it.
pub mod engine_telemetry;
// ADR 0037 §§7, 11: the engines' own spans, off unless the host turns them on.
pub mod engine_tracing;
pub mod forward;
// ADR 0028 §10: the engine-neutral arguments of a multi-node group member.
pub mod group;
pub mod kernel_builds;
// SPEC §7.2: one host-memory interpretation for observation and build bounds.
pub mod host_memory;
// SPEC §§6.4, 13.2: the bounded summary of an engine that exited before readiness.
pub mod launch_failure;
// ADR 0029: llama.cpp's `llama-server`.
pub mod llamacpp;
// ADR 0033: the LMCache server of a vLLM or SGLang launch.
pub mod lmcache;
// SPEC §9.1, §13.3 / T21 T37: the owner-only rule for capyctl's runtime helpers.
pub mod owner_only;
pub mod policy;
// ADR 0038 §9: a launch's descendants outside its process group.
pub mod process_tree;
pub mod protected;
pub mod resolve;
// SPEC §10 (issue #220): an inference request as the caller sent it.
pub mod request;
pub mod sglang;
// SPEC §13.2 / T20: the once-only guard of a launch's residency steps.
pub(crate) mod step_fence;
pub mod tensorfold;
// ADR 0038: TensorRT-LLM's `trtllm-serve` (kind `tensorrt-llm`).
pub mod tensorrt_llm;
pub mod traits;
pub mod vllm;

pub use policy::ParkPolicy;
pub use protected::{ProtectedDescriptorError, ProtectedLaunchDescriptors};

/// Where the park policy used to live, kept as a path only.
///
/// The Fake engine and the fake launcher left this crate for `capyctl-testkit`; the
/// owner's untracked live test still spells the policy's old location, and this
/// branch may not edit that file. Nothing else may use this path.
#[doc(hidden)]
pub mod fake {
    pub use crate::policy::ParkPolicy;
}
pub use traits::*;

#[cfg(test)]
mod tests {
    use super::traits::*;
    use std::time::Duration;

    /// A minimal adapter that honors the contract: with no engine behind it,
    /// every outcome is uncertain — never a false success.
    struct NullAdapter;

    #[async_trait::async_trait]
    impl EngineAdapter for NullAdapter {
        async fn inspect(&self, _member: &MemberRef) -> Result<EngineState, AdapterError> {
            Err(AdapterError::Uncertain("null adapter".into()))
        }
        async fn render_plan(&self, _plan: &PlanInput) -> Result<RenderedCommand, AdapterError> {
            Err(AdapterError::UnsupportedCapability)
        }
        async fn check_readiness(&self, _member: &MemberRef) -> Result<Readiness, AdapterError> {
            Err(AdapterError::Uncertain("null adapter".into()))
        }
        async fn prepare_park(&self, _member: &MemberRef) -> Result<Quiescence, AdapterError> {
            Err(AdapterError::Uncertain("null adapter".into()))
        }
        async fn park(
            &self,
            _member: &MemberRef,
            _level: ParkLevel,
        ) -> Result<ParkOutcome, AdapterError> {
            Err(AdapterError::Uncertain("null adapter".into()))
        }
        async fn restore(&self, _member: &MemberRef) -> Result<RestoreOutcome, AdapterError> {
            Err(AdapterError::Uncertain("null adapter".into()))
        }
        async fn reload_weights(&self, _member: &MemberRef) -> Result<ReloadOutcome, AdapterError> {
            Err(AdapterError::Uncertain("null adapter".into()))
        }
        async fn observe_work(&self, _member: &MemberRef) -> Result<WorkObservation, AdapterError> {
            Err(AdapterError::Uncertain("null adapter".into()))
        }
        async fn cancel_work(
            &self,
            _member: &MemberRef,
            _req: &RequestRef,
            _require_ack: bool,
        ) -> Result<CancellationOutcome, AdapterError> {
            // The contract: no ack → uncertainty, never success.
            Ok(CancellationOutcome::Uncertain)
        }
    }

    fn member() -> MemberRef {
        MemberRef {
            deployment_id: "d-1".into(),
            member_id: "m-1".into(),
        }
    }

    #[tokio::test]
    async fn cancel_without_ack_is_uncertain_never_success() {
        let adapter = NullAdapter;
        let req = RequestRef { id: "r-1".into() };
        let outcome = adapter.cancel_work(&member(), &req, false).await.unwrap();
        assert_eq!(outcome, CancellationOutcome::Uncertain);
    }

    #[tokio::test]
    async fn null_adapter_errors_are_uncertain_for_inspect() {
        let adapter = NullAdapter;
        assert!(matches!(
            adapter.inspect(&member()).await,
            Err(AdapterError::Uncertain(_))
        ));
    }

    #[test]
    fn payload_types_carry_the_fields_task_9_reads() {
        let state = EngineState {
            phase: Phase::Ready,
            retained_bytes: 1024,
            build_fingerprint: None,
        };
        assert_eq!(state.retained_bytes, 1024);
        assert_eq!(state.phase, Phase::Ready);

        let handle = OwnedHandle {
            pid: 4242,
            start_identity: 0xdead_beef_u128,
        };
        assert_eq!(handle.pid, 4242);
        assert_eq!(handle.start_identity, 0xdead_beef_u128);

        assert_eq!(HandleStatus::Valid, HandleStatus::Valid);
        assert_eq!(HandleStatus::StaleReused, HandleStatus::StaleReused);
        assert_eq!(HandleStatus::Gone, HandleStatus::Gone);

        let q = Quiescence {
            quiescent: true,
            unproven: None,
        };
        assert!(q.quiescent);
    }

    #[test]
    fn launcher_contract_is_object_safe_and_matches_handle_status() {
        fn assert_object_safe<T: Launcher + ?Sized>() {}
        assert_object_safe::<dyn Launcher>();

        struct NullLauncher;
        impl Launcher for NullLauncher {
            fn spawn(&self, _cmd: &RenderedCommand) -> Result<OwnedHandle, LauncherError> {
                Err(LauncherError::SpawnFailed("null launcher".into()))
            }
            fn terminate(
                &self,
                _h: &OwnedHandle,
                _grace: Duration,
            ) -> Result<ExitReport, LauncherError> {
                Err(LauncherError::TerminateFailed("null launcher".into()))
            }
            fn verify_handle(&self, _h: &OwnedHandle) -> HandleStatus {
                HandleStatus::Gone
            }
        }

        let l = NullLauncher;
        let cmd = RenderedCommand {
            argv: vec!["engine".into()],
            env: Default::default(),
        };
        assert!(l.spawn(&cmd).is_err());
        let h = OwnedHandle {
            pid: 1,
            start_identity: 1,
        };
        assert_eq!(l.verify_handle(&h), HandleStatus::Gone);
        assert!(l.terminate(&h, Duration::from_secs(1)).is_err());
    }
}
