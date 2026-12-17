//! SPEC §6.4: the reason and hint status shows for an operation's error.
//!
//! Status exposes the latest operation and its error. The recorded reason is
//! evidence written by the controller (already redacted at the writer); this
//! module bounds it once more for a status reader: one line, no engine log
//! tail, nothing that may quote a credential, and at most [`MAX_REASON_BYTES`].
//! The hint is fixed text per closed category, never detail from the engine,
//! a path, an option value or a credential.

/// The longest reason status shows.
pub const MAX_REASON_BYTES: usize = 512;

/// What a reason cut to its bound ends with, so a reader sees it was cut.
pub const ELLIPSIS: char = '…';

/// Initialize reached its deadline while owned compiler processes were observed.
pub const KERNEL_BUILD_TIMEOUT: &str = "kernel_build_timeout";

/// #458: the explicit KV cache grant cannot hold one full-length context.
pub const KV_CACHE_BELOW_ONE_CONTEXT: &str = "kv_cache_below_one_context";

/// Recognize the adapter's diagnostic, optionally inside the controller's
/// start or wake wrappers. Engine output or rejected argument names are not
/// diagnostic evidence.
pub fn is_kernel_build_timeout(reason: &str) -> bool {
    let mut reason = reason;
    loop {
        let unwrapped = [
            "launch failed: ",
            "coordinator service failed: ",
            "runtime ownership is uncertain: ",
        ]
        .into_iter()
        .find_map(|prefix| reason.strip_prefix(prefix));
        match unwrapped {
            Some(inner) => reason = inner,
            None => break,
        }
    }
    if let Some(wake) = reason.strip_prefix("instance ") {
        if let Some((instance, inner)) = wake.split_once(" wake outcome unknown (wake_uncertain: ")
        {
            if !instance.is_empty() && instance.bytes().all(|byte| byte.is_ascii_digit()) {
                reason = inner;
            }
        }
    } else if let Some(inner) = reason.strip_prefix("wake_uncertain: ") {
        reason = inner;
    }
    reason
        .strip_prefix(KERNEL_BUILD_TIMEOUT)
        .and_then(|tail| tail.strip_prefix(": "))
        .is_some_and(|detail| !detail.is_empty())
}

/// `text` within `max_bytes` bytes: as it is when it fits, else cut on a
/// character boundary and ended with [`ELLIPSIS`], the whole within the
/// bound. Found live 2026-10-15: a reason that leads with what to do keeps
/// it, and the cut is visible.
pub fn bound_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes.saturating_sub(ELLIPSIS.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ELLIPSIS}", &text[..end])
}

/// `text` within `max_chars` characters: as it is when it fits, else its
/// first `max_chars - 1` characters and [`ELLIPSIS`].
pub fn bound_chars(text: &str, max_chars: usize) -> String {
    if text.chars().nth(max_chars).is_none() {
        return text.to_owned();
    }
    let mut bounded: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    bounded.push(ELLIPSIS);
    bounded
}

/// Closed categories with an operator hint, most specific first, so a reason
/// that names several is classified by the most specific one.
const HINTS: &[(&str, &str)] = &[
    (
        "capability_missing:deep_park",
        "this engine installation lacks what parking (deep or host_backed) needs; declare residency restart_only, or use a build that provides it",
    ),
    (
        "capability_missing:core",
        "this engine installation lacks an interface every launch needs",
    ),
    (
        "installation_drift",
        "the installation changed since the host registered it and its host policy says installation_drift: refuse; restart the host agent to register it again",
    ),
    // #198 (ADR 0008 amendment 2026-10-30): Keystone loads SGLang from the
    // environment's site-packages and never runs a .pth file.
    (
        "installation_unsupported:editable",
        "SGLang is installed in editable mode (pip install -e, as in the lmsysorg/sglang image), which Keystone cannot load: it never runs the .pth file that reaches the package; reinstall SGLang without -e (pip install --no-deps --force-reinstall <the source checkout's python directory>), then start again",
    ),
    // #198: the protected SGLang entry's own closed code, named by the
    // launch failure summary.
    (
        "engine_import_failed",
        "SGLang could not be imported from its environment's site-packages; check that the environment's python3 can import sglang.srt.entrypoints.http_server, repair what it names, and start again",
    ),
    (
        KV_CACHE_BELOW_ONE_CONTEXT,
        "the KV cache grant cannot hold one request of the deployment's full context; raise engine_config.memory.kv_cache to at least the size the message names, or lower engine_config.context_length, then apply the deployment again and start it",
    ),
    (
        "placement_inventory_changed",
        "on the embedded standalone host, a selected GPU's identity differs from the deployment's saved inventory, or this boot could not corroborate it; if the cards changed, apply the deployment again so it records the current devices, then start again; if this boot could not confirm a device's identity, fix the disagreement between the driver's inventory and the GPU sample and restart the role (applying again does not help in that case)",
    ),
    (
        "placement_mapping_missing",
        "the launch has no trusted logical-to-physical GPU mapping; on the affected host, check the selected GPU identities and inventory publication, then reapply the deployment if its saved mapping is missing and start again",
    ),
    (
        "placement_digest_mismatch",
        "the launch's GPU inventory digest differs from fresh inventory; in the authenticated web UI, open the affected host page's Host configuration view and check device_inventory_digest; correct an outdated pin if present, then stop the deployment, restart the role on that host to collect fresh inventory, and start again",
    ),
    (
        "placement_observation_failed",
        "Keystone could not observe the selected GPUs on the affected host; check its NVIDIA driver, device visibility and selected GPU identities, then start again",
    ),
    (
        "placement_mismatch",
        "GPU placement could not be established; if the launch has no inventory digest, the role on the affected host published no GPU inventory at its current boot; check that role's boot inventory warning, Python interpreter, runtime trust check, collection timeout, host identity and device visibility, then restart the affected role and start again",
    ),
    (
        "checkpoint_mismatch",
        "the checkpoint's digest is not the one declared or recorded for this revision. A declared model.content_fingerprint of the form sha256:<64 hex> is Keystone's checkpoint digest over every file under the model directory, not a file hash: `keystone status deployment <name>` shows the measured one; set the field to it, or leave it out and Keystone measures it. Otherwise the checkpoint changed on the host: restore it, or deploy a new revision so it is measured again",
    ),
    // SPEC §13.3 / T67: vLLM and SGLang start offline (HF_HUB_OFFLINE=1,
    // TRANSFORMERS_OFFLINE=1), so nothing a local source lacks is fetched.
    (
        "source_incomplete:draft_config",
        "the draft model's directory on the host has no config file (config.json or params.json), and vLLM and SGLang start offline, so it cannot be fetched; add the file to the draft model's directory (or to its source's files list), then deploy the model again and start it",
    ),
    (
        "source_incomplete:config",
        "the model's directory on the host has no config file (config.json or params.json), or a vLLM --hf-config-path argument names a path on the host that is missing or holds none; vLLM and SGLang start offline, so it cannot be fetched; add the file to the directory, or to model.source.huggingface.files, then deploy the model again so its files are measured again, and start it; if the deployment or its engine profile states --hf-config-path with a path, correct that path instead",
    ),
    (
        "source_incomplete:tokenizer",
        "the model's directory on the host has no tokenizer file (tokenizer.json, tokenizer.model, tokenizer.model.v3, tekken.json, spiece.model, sentencepiece.bpe.model, vocab.json, vocab.txt, tiktoken.model or qwen.tiktoken; tokenizer_config.json alone does not count), or a vLLM --tokenizer argument names a path on the host that is missing or holds none; vLLM and SGLang start offline, so it cannot be fetched; add the file to the directory, or to model.source.huggingface.files, then deploy the model again so its files are measured again, and start it; if the deployment or its engine profile states --tokenizer with a path, correct that path instead",
    ),
    (
        "checkpoint_unverified",
        "the host could not measure the checkpoint; check that it exists and the host agent can read it",
    ),
    (
        "startup_requires_empty_host",
        "the model's startup peak is unmeasured and exceeds the host's managed limit, so its first start needs an empty host; start it with --evict to release the other engines there",
    ),
    (
        "residency_tier",
        "the deployment's declared residency does not park; stop it instead, or declare a parking residency",
    ),
    (
        "insufficient_memory",
        "the host cannot hold the launch now; stop or park another deployment there, or lower the deployment's memory request",
    ),
    (
        "insufficient_device_memory",
        "the GPU cannot hold the launch now; stop or park another deployment on that GPU, or lower the deployment's device memory request; a model larger than one GPU runs on several with topology: {tensor_parallel: N} (the refusal names the size that fits)",
    ),
    // ADR 0035 §1, §13: no allowed host has enough identical discrete GPUs.
    (
        "insufficient_gpus",
        "no allowed host has as many identical discrete GPUs as the deployment's tensor_parallel; lower it to a size the refusal names, or use topology: auto",
    ),
    // ADR 0019 (final review M4): a device domain without a fresh reading
    // closes admission on it.
    (
        "device_unobserved",
        "the GPU could not be read, so nothing is admitted on it; check that nvidia-smi runs and lists the GPU on that host",
    ),
    (
        "no_host_fits",
        "no allowed host has room without eviction; start it with --evict, or free capacity on an allowed host",
    ),
    (
        "insufficient_capacity",
        "no allowed host has room without eviction; start it with --evict, or free capacity on an allowed host",
    ),
    (
        KERNEL_BUILD_TIMEOUT,
        "check that the engine's kernel cache is writable and persists between launches; Keystone does not remove it, but cannot guarantee cached builds survive; after cleanup is proven, retry this revision with --initialize-timeout for a longer Start, or set timeouts.initialize/timeouts.wake in a new revision; the host's request_deadline must permit the window",
    ),
    (
        "engine_argument_rejected",
        "the engine refused an argument the deployment passes; correct engine_config (including extra_args) and deploy a new revision",
    ),
    (
        "engine_exited",
        "the engine exited before it was ready; check the deployment's engine_config and the end of the instance's engine log (redacted, from GET /management/v1/deployments/<id>/engine-log, or the host's private log file)",
    ),
    (
        "port_conflict",
        "another program listens on the engine port keystone leased for this launch; start again (the next start leases a free port), or give keystone another range with --engine-ports",
    ),
    // ADR 0029 §6: llama-server fills every option Keystone leaves unset from
    // the machine-wide file.
    (
        "engine_config_file",
        "/etc/llama.cpp/config.ini exists on the host, and llama.cpp would take settings Keystone cannot see from it; remove the file to run llama.cpp there",
    ),
    // ADR 0029 §10, SPEC §8.2: the slot settings llama-server reported after
    // parsing its command line are not the rendered ones.
    (
        "effective_args_mismatch",
        "the engine reported other settings than keystone rendered (llama.cpp: slot count, context window, or its metrics and slots endpoints; TensorFold native: /health max_batch_size against --parallel); check the engine version and the end of the instance's engine log",
    ),
    // ADR 0028 §10 (found live 2026-10-15, MN3): TensorFold loads libnccl at
    // run time; a group member's installation must hold it.
    (
        "nccl_library_missing",
        "the TensorFold installation holds no libnccl, which a multi-node group needs; install the nvidia-nccl wheel into the engine's environment (pip install nvidia-nccl-cu12, or the build matching its CUDA), then start again",
    ),
    // ADR 0039 §4: zero data retention refuses the native TensorFold line's
    // compaction and disk-writing options (the deployment's at resolution,
    // the host's at placement).
    (
        "retention_zero:compaction",
        "`retention: zero` does not allow TensorFold native's compaction options (--compact-at, --compact-keep, --compact-memory); remove them from the arguments, or run without `retention: zero`",
    ),
    (
        "retention_zero:engine_disk",
        "`retention: zero` does not allow TensorFold native's options that write request state to disk (--compact-memory, --record, --learn*, --recall*); remove them from the arguments, or run without `retention: zero`",
    ),
    // ADR 0039 §15: an older host cannot run the native line.
    (
        "host_capability_missing:tensorfold_native",
        "the host's agent predates TensorFold's native line; upgrade the host agent, or run the deployment on a TensorFold 0.6 profile",
    ),
    // ADR 0039 §14: the custom engine's loopback check on the native line.
    (
        "tensorfold_listener_exposed",
        "the TensorFold native engine listened on an address other than 127.0.0.1 or ::1, so the launch was stopped; remove the engine arguments that open another listener and start again",
    ),
];

/// Text a status reader must not see quoted (lower-cased comparison).
const SENSITIVE: &[&str] = &[
    "bearer",
    "authorization",
    "api_key",
    "api-key",
    "apikey",
    "password",
    "secret",
    "token=",
    "key=",
    "private key",
];

/// Whether `code` is a closed diagnostic code (`[a-z0-9_:.]`, at most 64
/// bytes), the only shape an operation's error code is shown in.
pub fn is_closed_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_:.".contains(&b))
}

/// The fixed operator hint for a closed category, if it has one.
pub fn operator_hint(code: &str) -> Option<&'static str> {
    HINTS
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(_, hint)| *hint)
}

/// The closed category a recorded failure belongs to: the most specific code
/// the reason names, else what the reason says happened to the engine, else
/// the operation's own error code when it has a hint.
pub fn classify(error_code: Option<&str>, reason: &str) -> Option<&'static str> {
    if is_kernel_build_timeout(reason) {
        return Some(KERNEL_BUILD_TIMEOUT);
    }
    if let Some((code, _)) = HINTS
        .iter()
        .find(|(code, _)| *code != KERNEL_BUILD_TIMEOUT && reason.contains(code))
    {
        return Some(code);
    }
    if reason.contains("rejected argument") || reason.contains("rejected its argument") {
        return Some("engine_argument_rejected");
    }
    if reason.contains("exited before readiness") {
        return Some("engine_exited");
    }
    let code = error_code?;
    HINTS
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(known, _)| *known)
}

/// The recorded reason as status shows it, before its bound, or `None` when
/// nothing may be shown. Status classifies this, then bounds it with
/// [`bound_bytes`] to [`MAX_REASON_BYTES`], so a closed code the bound would
/// cut still picks the hint.
///
/// Only the first line is kept (an engine log tail never follows it), the
/// journal's `deployment <id>: ` prefix and the coordinator's service wrapper
/// are removed, and a reason that may quote a credential is withheld.
pub fn public_text(evidence: &str) -> Option<String> {
    let mut text = evidence.lines().next()?.trim();
    // A structured journal record is evidence for tools, not a reason.
    if text.starts_with('{') || text.starts_with('[') {
        return None;
    }
    if let Some(rest) = text.strip_prefix("deployment ") {
        if let Some((id, tail)) = rest.split_once(": ") {
            if !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            {
                text = tail;
            }
        }
    }
    let owned = text.replace("coordinator service failed: ", "");
    let mut text = owned.as_str();
    for marker in ["; log tail:", " log tail:", "log tail:"] {
        if let Some((head, _)) = text.split_once(marker) {
            text = head;
        }
    }
    let text = text.trim().trim_end_matches([';', ':', ',']).trim();
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if SENSITIVE.iter().any(|marker| lower.contains(marker)) {
        return Some(
            "the recorded reason is withheld from status because it may quote a credential".into(),
        );
    }
    Some(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    // T08 T20: only emitted start/wake wrappers may carry the build diagnostic.
    #[test]
    fn kernel_build_timeout_requires_diagnostic_evidence() {
        let diagnostic =
            "kernel_build_timeout: readiness deadline reached; compiler processes observed";
        for reason in [
            diagnostic.to_owned(),
            format!("runtime ownership is uncertain: {diagnostic}"),
            format!("launch failed: runtime ownership is uncertain: {diagnostic}"),
            format!("launch failed: coordinator service failed: runtime ownership is uncertain: {diagnostic}"),
            format!("instance 12 wake outcome unknown (wake_uncertain: {diagnostic})"),
            format!("instance 12 wake outcome unknown (wake_uncertain: {diagnostic}); its reservation, claim and closed gate are retained until a stop proves the group gone"),
            format!("wake_uncertain: {diagnostic}"),
        ] {
            assert!(is_kernel_build_timeout(&reason), "{reason}");
            assert_eq!(
                classify(Some("launch_failed"), &reason),
                Some(KERNEL_BUILD_TIMEOUT)
            );
        }
        for reason in [
            "engine rejected argument --kernel_build_timeout",
            "engine log: kernel_build_timeout: not a controller diagnostic",
            "kernel_build_timeout_extra: deadline",
            "kernel_build_timeout deadline",
            "instance N wake outcome unknown (wake_uncertain: kernel_build_timeout: deadline)",
        ] {
            assert!(!is_kernel_build_timeout(reason), "{reason}");
            assert_ne!(
                classify(Some("launch_failed"), reason),
                Some(KERNEL_BUILD_TIMEOUT)
            );
        }
        assert_eq!(
            classify(
                Some("launch_failed"),
                "engine rejected argument --kernel_build_timeout"
            ),
            Some("engine_argument_rejected")
        );
        assert_eq!(
            classify(Some(KERNEL_BUILD_TIMEOUT), ""),
            Some(KERNEL_BUILD_TIMEOUT)
        );
        let hint = operator_hint(KERNEL_BUILD_TIMEOUT).unwrap();
        for advice in [
            "writable",
            "persists",
            "timeouts.initialize",
            "--initialize-timeout",
            "timeouts.wake",
            "request_deadline",
        ] {
            assert!(hint.contains(advice), "{hint}");
        }
        assert!(!hint.contains("3600"));
    }

    // T26 (ADR 0019, final review M4): an unobserved GPU is classified and
    // carries an operator hint naming what to check.
    #[test]
    fn an_unobserved_gpu_has_a_hint() {
        let reason = "admission closed on gpu0: device_unobserved (no fresh GPU sample)";
        assert_eq!(classify(None, reason), Some("device_unobserved"));
        let hint = operator_hint("device_unobserved").unwrap();
        assert!(hint.contains("nvidia-smi"), "{hint}");
    }

    // T08 T29 (SPEC §6.4): a status reader sees the reason, never a log tail,
    // the journal's own prefix, or the coordinator's wrapper.
    #[test]
    fn a_reason_keeps_one_line_without_the_log_tail() {
        let evidence = "deployment 01ABC: launch failed: coordinator service failed: engine exited before readiness; log tail:\nValueError: --moe-backend bogus\nsecret";
        assert_eq!(
            public_text(evidence).as_deref(),
            Some("launch failed: engine exited before readiness")
        );
    }

    // T08: a structured journal record is not a reason.
    #[test]
    fn a_structured_record_is_not_a_reason() {
        assert_eq!(public_text(r#"{"event":"quiesce_unknown"}"#), None);
        assert_eq!(public_text(""), None);
        assert_eq!(public_text("\nsecond line"), None);
    }

    // T29: anything that may quote a credential is withheld, and the reason
    // is bounded.
    #[test]
    fn a_reason_that_may_quote_a_credential_is_withheld_and_long_ones_are_bounded() {
        let withheld = public_text("launch failed: header Authorization: Bearer abc").unwrap();
        assert!(!withheld.contains("abc"));
        assert!(withheld.contains("withheld"));
        let long = bound_bytes(&public_text(&"é".repeat(600)).unwrap(), MAX_REASON_BYTES);
        assert!(long.len() <= MAX_REASON_BYTES);
    }

    // T08 T29 (found live 2026-10-15): a bounded reason is cut on a character
    // boundary and ends in a visible ellipsis, within the bound; one that
    // fits is kept as it is. A reason that leads with what to do keeps it
    // however long its figures run.
    #[test]
    fn a_cut_reason_ends_in_an_ellipsis_and_keeps_its_lead() {
        let fits = "x".repeat(MAX_REASON_BYTES);
        assert_eq!(bound_bytes(&fits, MAX_REASON_BYTES), fits);
        for long in [
            "é".repeat(600),
            "x".repeat(600),
            format!("x{}", "é".repeat(600)),
        ] {
            let cut = bound_bytes(&long, MAX_REASON_BYTES);
            assert!(cut.len() <= MAX_REASON_BYTES, "{}", cut.len());
            assert!(cut.len() > MAX_REASON_BYTES - 5, "{}", cut.len());
            assert!(cut.ends_with(ELLIPSIS), "{cut}");
            assert!(long.starts_with(cut.trim_end_matches(ELLIPSIS)));
        }
        let lead = "raise engine_config.memory.request to \"75GiB\" (80530636800 bytes)";
        let reason = format!("{lead}: {}", "71163366912 bytes in all; ".repeat(100));
        let cut = bound_bytes(&reason, MAX_REASON_BYTES);
        assert!(cut.starts_with(lead) && cut.ends_with(ELLIPSIS), "{cut}");
        assert_eq!(bound_chars("ééé", 3), "ééé");
        assert_eq!(bound_chars("éééé", 3), "éé…");
    }

    // T08 T29: the most specific closed category the reason names picks the
    // hint; the engine's own exit is classified from what the reason says.
    #[test]
    fn classification_prefers_the_named_category() {
        let refused =
            "host policy refused the launch before any effect: capability_missing:deep_park";
        assert_eq!(
            classify(Some("launch_failed"), refused),
            Some("capability_missing:deep_park")
        );
        assert!(operator_hint("capability_missing:deep_park")
            .unwrap()
            .contains("restart_only"));
        assert_eq!(
            classify(Some("launch_failed"), "engine launch failed: the engine exited before readiness with exit code 2; it rejected argument --moe-backend"),
            Some("engine_argument_rejected")
        );
        assert_eq!(
            classify(Some("launch_failed"), "engine exited before readiness"),
            Some("engine_exited")
        );
        assert_eq!(
            classify(Some("startup_requires_empty_host"), ""),
            Some("startup_requires_empty_host")
        );
        assert_eq!(classify(Some("launch_failed"), "something else"), None);
        assert!(operator_hint("startup_requires_empty_host")
            .unwrap()
            .contains("--evict"));
        // #198: an editable SGLang refused before any effect, and an SGLang
        // its entry could not import, each have their own hint.
        let refused =
            "host policy refused the launch before any effect: installation_unsupported:editable";
        assert_eq!(
            classify(Some("launch_failed"), refused),
            Some("installation_unsupported:editable")
        );
        assert!(operator_hint("installation_unsupported:editable")
            .unwrap()
            .contains("without -e"));
        // T67: an incomplete local source is named, with what to add.
        for (code, names) in [
            ("source_incomplete:config", "config.json"),
            ("source_incomplete:tokenizer", "qwen.tiktoken"),
            ("source_incomplete:draft_config", "draft model"),
            // A vLLM pass-through that names a bad path gets the same code;
            // the hint has to say so, or following it never clears it.
            ("source_incomplete:config", "--hf-config-path with a path"),
            ("source_incomplete:tokenizer", "--tokenizer with a path"),
        ] {
            let refused = format!("host policy refused the launch before any effect: {code}");
            assert_eq!(classify(Some("launch_failed"), &refused), Some(code));
            assert!(operator_hint(code).unwrap().contains(names), "{code}");
            assert!(is_closed_code(code));
        }
        assert_eq!(
            classify(Some("launch_failed"), "engine launch failed: the engine exited before readiness; engine_import_failed: SGLang could not be imported"),
            Some("engine_import_failed")
        );
        assert!(operator_hint("engine_import_failed")
            .unwrap()
            .contains("sglang.srt.entrypoints.http_server"));
    }

    // T22: placement refusals retain distinct operator actions.
    #[test]
    fn placement_startup_failures_have_specific_hints() {
        for code in [
            "placement_inventory_changed",
            "placement_mapping_missing",
            "placement_digest_mismatch",
            "placement_observation_failed",
            "placement_mismatch",
        ] {
            let reason = format!("the engine exited before readiness; {code}");
            assert_eq!(classify(Some("launch_failed"), &reason), Some(code));
            assert_eq!(classify(Some(code), ""), Some(code));
            assert!(operator_hint(code).is_some());
        }
    }

    // Old journals keep only their safe first line. A code in an old log
    // tail is not evidence that status can classify or display.
    #[test]
    fn legacy_placement_log_tails_remain_generic_engine_failures() {
        let evidence = "deployment 01ABC: engine exited before readiness; log tail:\n\
                        sglang_startup_failed: placement_failed";
        let reason = public_text(evidence).unwrap();
        assert_eq!(reason, "engine exited before readiness");
        assert_eq!(
            classify(Some("launch_failed"), &reason),
            Some("engine_exited")
        );
        assert!(operator_hint("placement_failed").is_none());
    }

    #[test]
    fn inventory_digest_hint_names_operator_views_and_role_recovery() {
        let hint = operator_hint("placement_digest_mismatch").unwrap();
        assert!(hint.contains("host page"));
        assert!(hint.contains("authenticated web UI"));
        assert!(hint.contains("Host configuration"));
        assert!(hint.contains("device_inventory_digest"));
        assert!(hint.contains("stop the deployment"));
        assert!(hint.contains("restart the role on that host"));
        assert!(!hint.contains("GET /") && !hint.contains("host role"));
    }

    #[test]
    fn missing_and_changed_inventory_require_distinct_recovery() {
        let missing = operator_hint("placement_mismatch").unwrap();
        assert!(missing.contains("role on the affected host published no GPU inventory"));
        assert!(missing.contains("at its current boot"));
        for check in [
            "boot inventory warning",
            "Python interpreter",
            "runtime trust check",
            "collection timeout",
            "host identity",
            "device visibility",
            "restart the affected role",
        ] {
            assert!(missing.contains(check), "{missing}");
        }
        let changed = operator_hint("placement_inventory_changed").unwrap();
        assert!(changed.contains("embedded standalone host"));
        assert!(changed.contains("apply the deployment again"));
        assert!(changed.contains("restart the role"));
        assert!(changed.contains("applying again does not help"));
        assert!(!changed.contains("enrolled"));
    }

    // T16 (found live 2026-10-03; SPEC §13.3 amended 2026-10-08): every
    // engine's output is kept, redacted, so the hint that sends an operator to
    // the log names where to read it; a launch refused for its engine port
    // names what to do.
    #[test]
    fn hints_name_the_engine_log_and_a_busy_engine_port() {
        assert!(operator_hint("engine_exited")
            .unwrap()
            .contains("/engine-log"));
        assert_eq!(
            classify(Some("launch_failed"), "launch refused: port_conflict"),
            Some("port_conflict")
        );
        assert!(operator_hint("port_conflict")
            .unwrap()
            .contains("--engine-ports"));
    }

    // Found live 2026-10-04: a weight file's SHA-256 declared as
    // `content_fingerprint` was refused with no word of what the field holds.
    #[test]
    fn a_checkpoint_mismatch_says_what_the_fingerprint_is() {
        let hint = operator_hint("checkpoint_mismatch").unwrap();
        assert!(hint.contains("model.content_fingerprint"), "{hint}");
        assert!(hint.contains("not a file hash"), "{hint}");
        assert!(hint.contains("keystone status deployment"), "{hint}");
    }

    // T29: only a closed code is shown as an operation's error code.
    #[test]
    fn only_closed_codes_are_shown() {
        assert!(is_closed_code("launch_failed"));
        assert!(is_closed_code("capability_missing:deep_park"));
        assert!(!is_closed_code("SECRET-ERROR"));
        assert!(!is_closed_code(""));
        assert!(!is_closed_code(&"a".repeat(65)));
    }

    // T41 (ADR 0039 §§4, 14, 15): the native TensorFold line's codes are
    // classified from a recorded reason and carry their fix.
    #[test]
    fn the_native_tensorfold_codes_have_hints() {
        for (reason, code, fix) in [
            (
                "retention_zero:compaction: no allowed host can run the deployment as declared",
                "retention_zero:compaction",
                "--compact-at",
            ),
            (
                "retention_zero:engine_disk: `--record` writes request state to disk",
                "retention_zero:engine_disk",
                "--record",
            ),
            (
                "host_capability_missing:tensorfold_native: no allowed host",
                "host_capability_missing:tensorfold_native",
                "upgrade the host agent",
            ),
            (
                "tensorfold_listener_exposed: 0.0.0.0:9000",
                "tensorfold_listener_exposed",
                "127.0.0.1",
            ),
        ] {
            assert_eq!(classify(None, reason), Some(code), "{reason}");
            assert!(is_closed_code(code));
            assert!(operator_hint(code).unwrap().contains(fix), "{code}");
        }
    }
}
