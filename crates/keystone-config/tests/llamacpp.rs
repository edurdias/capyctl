//! ADR 0029: the llama.cpp engine kind, its registration rules, its option
//! policy and its resolution. CPU tests only; none of this qualifies
//! llama.cpp (only the live rows LC1–LC6 do).

use keystone_config::checkpoint_layout::{pick_gguf, projector_file};
use keystone_config::context_fit::{
    fit_for_effective, fit_on_remote_host, max_running_for_effective, MaxRunningSource,
    StreamsSource,
};
use keystone_config::effective::{
    decode_effective_snapshot, resolve_effective, resolve_effective_with_checkpoint,
    validate_declared_resources, CheckpointFacts,
};
use keystone_config::engine_policy::{
    sensitivity, validate_extra_args, validate_profile_args, Engine, ExtraArgsContext,
    ProfileArgError, Sensitivity,
};
use keystone_config::llamacpp::{
    system_config_file, system_config_refusal, LlamacppBuild, RESERVED_NEVER_RENDERED,
    RESERVED_RENDERED, SENSITIVE,
};
use keystone_config::registration::{
    check_profile, is_verified, is_verified_in, listed_version, profile_document, ProfileSpec,
    ENVIRONMENT_PROFILES,
};
use keystone_config::ConfigErrorCode;
use keystone_domain::gguf::{GgufFacts, GgufKv, GgufKvShape};
use keystone_domain::launch::{LaunchSettings, LlamacppGpuLayers, SettingSource};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn spec(deep_park: bool) -> ProfileSpec {
    ProfileSpec {
        engine: Engine::Llamacpp,
        executable: "/opt/llama.cpp/bin/llama-server".into(),
        build_fingerprint: "0.6.0+d812350".into(),
        deep_park,
        installation_drift: keystone_config::effective::InstallationDrift::Warn,
        args: vec![],
        cuda_home: None,
        approved_options: vec![],
        approved_paths: vec![],
        env: Default::default(),
        approved_env: vec![],
        trust_remote_code: false,
        lmcache: None,
        line: Default::default(),
        native: None,
    }
}

// T42 T01 (ADR 0029 §1): the serde name, the closed name list and the
// environment profile name.
#[test]
fn llamacpp_is_a_named_engine() {
    assert_eq!(Engine::from_name("llamacpp"), Some(Engine::Llamacpp));
    assert_eq!(Engine::Llamacpp.name(), "llamacpp");
    assert_eq!(serde_json::to_value(Engine::Llamacpp).unwrap(), "llamacpp");
    assert_eq!(
        serde_json::from_value::<Engine>(json!("llamacpp")).unwrap(),
        Engine::Llamacpp
    );
    for spelling in ["llama.cpp", "llama-cpp", "LlamaCpp", "llama-server"] {
        assert_eq!(Engine::from_name(spelling), None, "{spelling}");
    }
    assert!(Engine::ALL.ends_with(&[Engine::Llamacpp, Engine::Custom]));
    assert!(ENVIRONMENT_PROFILES.contains(&"local-llamacpp"));
}

// T42 (ADR 0029 §2): the version line of `--version`'s standard error; the
// build number is not kept, and the fingerprint is `<version>+<commit>`.
#[test]
fn the_version_line_parses_and_the_build_number_is_dropped() {
    let text = "version: 0.6.0 (build 1, commit d812350)\nbuilt with GNU 15.2.0 for Linux x86_64\n";
    let build = LlamacppBuild::parse_version_output(text).unwrap();
    assert_eq!(build.version, "0.6.0");
    assert_eq!(build.commit, "d812350");
    assert_eq!(build.fingerprint(), "0.6.0+d812350");
    let other_clone = LlamacppBuild::parse_version_output(
        "ggml_cuda_init: found 1 CUDA devices\nversion: 0.6.0 (build 9137, commit d812350)\n",
    )
    .unwrap();
    assert_eq!(other_clone.fingerprint(), build.fingerprint());
    for broken in [
        "",
        "0.6.0\n",
        "llama-server 0.6.0\n",
        "version: 0.6.0\n",
        "version: 0.6.0 (build 1)\n",
        "version: 0.6.0 (build x, commit d812350)\n",
        "version: 0.6.0 (build 1, commit d812350\n",
        "version: 0.6 0 (build 1, commit d812350)\n",
        "version: 0.6.0 (build 1, commit d81+350)\n",
    ] {
        assert_eq!(
            LlamacppBuild::parse_version_output(broken),
            None,
            "{broken:?}"
        );
    }
    assert_eq!(
        LlamacppBuild::from_fingerprint("0.6.0+d812350"),
        Some(build.clone())
    );
}

// T42 (ADR 0029 §2, ruling 2): under a verified table naming 0.6.0, a
// `0.6.0-dev` build of the tag's commit lists as 0.6.0; another commit, or
// 0.5.0, is custom. The real table gains 0.6.0 only with the live rows.
#[test]
fn a_dev_build_of_the_tag_commit_lists_as_the_release() {
    let table = [(Engine::Llamacpp, "0.6.0")];
    let verified = |version: &str| is_verified_in(&table, Engine::Llamacpp, version);
    assert!(verified("0.6.0+d812350"));
    assert!(verified("0.6.0-dev+d812350"));
    assert!(verified("0.6.0-dev+D812350"));
    assert!(
        verified("0.6.0-dev+d8123501234abcd"),
        "a longer abbreviation"
    );
    assert!(verified("0.6.0"), "a version alone, as a role may state it");
    assert!(!verified("0.6.0-dev+abc1234"));
    assert!(
        !verified("0.6.0-dev+d81235"),
        "shorter than any abbreviation"
    );
    assert!(!verified("0.6.0-dev"));
    assert!(!verified("0.5.0+d812350"));
    assert!(!verified("0.5.0-dev+d812350"));
    assert!(!verified("unknown"));
    assert!(!is_verified_in(&table, Engine::Vllm, "0.6.0-dev+d812350"));
    assert!(!is_verified(Engine::Llamacpp, "0.6.0+d812350"));
    assert!(!is_verified(Engine::Llamacpp, "0.6.0-dev+d812350"));
}

// T42 (ADR 0029 §2): exact release-tag dev builds normalize, not arbitrary devs.
#[test]
fn newer_tag_fingerprints_normalize_without_qualification() {
    for (version, commit) in [
        ("0.7.0", "620d2225cc436ab0b001e3200e590e3b286ef9ab"),
        ("0.9.0", "cd959bae99ff4bed22bef2604f45241c09bbb8c8"),
        ("1.0.0", "b1b770d90d94cad9e9ea5b993bdbc383a522fb28"),
        ("1.1.0", "171527522610996f5f0acf12334e185156ca8f44"),
    ] {
        let table = [(Engine::Llamacpp, version)];
        for hash in [&commit[..7], &commit[..12], commit] {
            for suffix in ["", "-dev"] {
                let fingerprint = format!("{version}{suffix}+{hash}");
                assert!(is_verified_in(&table, Engine::Llamacpp, &fingerprint));
                assert!(!is_verified(Engine::Llamacpp, &fingerprint));
            }
        }
        assert!(!is_verified_in(
            &table,
            Engine::Llamacpp,
            &format!("{version}-dev+abcdef0")
        ));
    }
}

// T42 (ADR 0029 §2): a llama.cpp listing shows the fingerprint `engine add`
// read, not the library version the host reports; the other engines keep
// the reported version.
#[test]
fn a_llamacpp_listing_shows_its_fingerprint() {
    assert_eq!(
        listed_version(
            Some(Engine::Llamacpp),
            Some("0.6.0"),
            Some("0.6.0-dev+abc1234")
        ),
        "0.6.0-dev+abc1234"
    );
    assert_eq!(
        listed_version(Some(Engine::Vllm), Some("0.30.0"), Some("0.29.0")),
        "0.30.0"
    );
    assert_eq!(
        listed_version(Some(Engine::Vllm), Some(""), Some("0.29.0")),
        "0.29.0"
    );
    assert_eq!(listed_version(None, None, None), "unknown");
}

// T42 T21 (ADR 0029 §2): the profile `engine add` writes has deep parking
// disabled and passes; one that parks is refused `capability_missing`.
#[test]
fn a_llamacpp_profile_never_parks() {
    let profile = profile_document(&spec(false));
    assert_eq!(profile["engine"], "llamacpp");
    assert_eq!(profile["build_fingerprint"], "0.6.0+d812350");
    assert_eq!(profile["security"]["deep_park"], "disabled");
    check_profile("llamacpp", &profile).unwrap();
    let error = check_profile("llamacpp", &profile_document(&spec(true))).unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::UnsupportedCombination);
    assert!(error.detail.contains("capability_missing"), "{error}");
}

/// ADR 0029: old captured help plus source-only release inventories.
const OPTION_FIXTURES: &[&str] = &[
    include_str!("fixtures/llama-server-0.6.0-options.txt"),
    include_str!("fixtures/llama-server-0.9.0-options.txt"),
    include_str!("fixtures/llama-server-1.0.0-options.txt"),
    include_str!("fixtures/llama-server-1.1.0-options.txt"),
];

fn option_rows(text: &'static str) -> Vec<Vec<&'static str>> {
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| line.split_whitespace().collect())
        .collect()
}

fn options() -> Vec<Vec<&'static str>> {
    OPTION_FIXTURES
        .iter()
        .flat_map(|text| option_rows(text))
        .collect()
}

// T42 T43: the major version is numeric, including a tag built in dev mode.
#[test]
fn major_releases_parse_order_and_display_without_becoming_qualified() {
    use keystone_config::decisions::EngineVersion;
    let previous = EngineVersion::new(0, 9, 0);
    for (release, commit) in [("1.0.0", "b1b770d9"), ("1.1.0", "17152752")] {
        for suffix in ["", "-dev"] {
            let fingerprint = format!("{release}{suffix}+{commit}");
            let version = EngineVersion::parse(&fingerprint).unwrap();
            assert!(version.at_least(&previous));
            assert_eq!(version.major, 1);
            assert_eq!(
                version.to_string(),
                format!(
                    "{release}{}",
                    if suffix.is_empty() {
                        ""
                    } else {
                        " (pre-release)"
                    }
                )
            );
            assert!(
                keystone_config::decisions::engine_refusal(Engine::Llamacpp, &fingerprint)
                    .is_none()
            );
            let build = LlamacppBuild::parse_version_output(&format!(
                "version: {release}{suffix} (build 1, commit {commit})\n"
            ))
            .unwrap();
            assert_eq!(build.release(), release);
            assert_eq!(build.fingerprint(), fingerprint);
            assert_eq!(
                listed_version(Some(Engine::Llamacpp), Some(release), Some(&fingerprint)),
                fingerprint
            );
            assert!(!is_verified(Engine::Llamacpp, &fingerprint));
        }
    }
    assert!(!EngineVersion::new(0, 99, 99).at_least(&EngineVersion::new(1, 0, 0)));
    assert!(EngineVersion::new(1, 1, 0).at_least(&EngineVersion::new(1, 0, 0)));
    assert!(!EngineVersion::new(1, 0, 0).at_least(&EngineVersion::new(1, 1, 0)));
}

// T42 T14 T21: every server-option addition/removal across the major boundary
// comes from the source inventory, with the new boundary-changing switches closed.
#[test]
fn release_option_deltas_have_deliberate_ownership() {
    let names = |index| {
        option_rows(OPTION_FIXTURES[index])
            .into_iter()
            .flatten()
            .collect::<BTreeSet<_>>()
    };
    let old = names(1);
    let one = names(2);
    let latest = names(3);
    assert_eq!(
        one.difference(&old).copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "--allow-unauthenticated-tools",
            "--media-allow-private-urls",
            "--moe-cache-cpu-share",
            "--ple",
            "--shard",
            "--tts-lang",
            "--tts-voice",
        ])
    );
    assert_eq!(
        old.difference(&one).copied().collect::<Vec<_>>(),
        ["--defrag-thold"]
    );
    assert_eq!(
        latest.difference(&one).copied().collect::<BTreeSet<_>>(),
        BTreeSet::from(["--ui-agent", "--ui-mcp-proxy-allow-private-urls"])
    );
    assert!(one.difference(&latest).next().is_none());
    for name in [
        "--ple",
        "--shard",
        "--allow-unauthenticated-tools",
        "--media-allow-private-urls",
        "--ui-agent",
        "--ui-mcp-proxy-allow-private-urls",
        "--lookup-cache-dynamic",
    ] {
        assert!(
            reserved_refusal(extra(&[name, "/srv/cache"], &[name], &["/srv"], &[])),
            "{name}"
        );
        assert!(
            validate_profile_args(
                Engine::Llamacpp,
                Default::default(),
                &args(&[name, "1"]),
                false
            )
            .is_err(),
            "{name}"
        );
    }
    for list in [
        ["--moe-cache-cpu-share", "0.5"],
        ["--tts-lang", "en"],
        ["--tts-voice", "default"],
        // Removed upstream in 1.0: ordinary pass-through, rejected by that server.
        ["--defrag-thold", "0.1"],
    ] {
        extra(&list, &[], &[], &[]).unwrap();
    }
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// `--a-b-c` as `--a_b_c`, which llama-server reads as the same option.
fn underscored(name: &str) -> String {
    format!("--{}", name.trim_start_matches("--").replace('-', "_"))
}

fn extra(
    list: &[&str],
    approved: &[&str],
    paths: &[&str],
    fixed: &[&str],
) -> Result<(), ProfileArgError> {
    let approved: BTreeSet<String> = approved.iter().map(|name| (*name).to_owned()).collect();
    let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let fixed = keystone_config::engine_policy::option_names(&args(fixed)).unwrap();
    validate_extra_args(
        &args(list),
        &ExtraArgsContext {
            engine: Engine::Llamacpp,
            api: keystone_config::effective::DeploymentApi::Chat,
            line: Default::default(),
            sleep_mode: false,
            approved_options: &approved,
            approved_paths: &paths,
            checkpoint_root: None,
            host_fixed: &fixed,
        },
    )
}

fn reserved_refusal(result: Result<(), ProfileArgError>) -> bool {
    matches!(
        result,
        Err(ProfileArgError::Reserved(_) | ProfileArgError::ReservedField { .. })
    )
}

// T42 T14 (ADR 0029 §6): every reserved option is refused in the extra and
// host-fixed arguments, in each of its spellings and each `_` spelling.
#[test]
fn every_reserved_spelling_is_refused() {
    for row in RESERVED_RENDERED.iter().chain(RESERVED_NEVER_RENDERED) {
        for name in *row {
            for spelling in [(*name).to_owned(), underscored(name)] {
                let refused = |list: &[&str]| {
                    reserved_refusal(extra(list, &[], &[], &[]))
                        && reserved_refusal(validate_profile_args(
                            Engine::Llamacpp,
                            Default::default(),
                            &args(list),
                            false,
                        ))
                };
                assert!(refused(&[&spelling]), "{spelling}");
                assert!(refused(&[&spelling, "1"]), "{spelling} 1");
                assert!(extra(&[&format!("{spelling}=1")], &[], &[], &[]).is_err());
                assert!(validate_profile_args(
                    Engine::Llamacpp,
                    Default::default(),
                    &args(&[&format!("{spelling}=1")]),
                    false,
                )
                .is_err());
            }
        }
    }
}

// T42 T14 (ADR 0029 §6, review focus 1): a hand-written command's context
// and slot count are refused, naming the fields that set them.
#[test]
fn a_hand_written_context_and_parallel_are_refused_with_the_fields_named() {
    for (list, field) in [
        (["--ctx-size", "32768"], "context_length"),
        (["--parallel", "4"], "max_concurrent_requests"),
    ] {
        let error = extra(&list, &[], &[], &[]).unwrap_err();
        assert_eq!(
            error,
            ProfileArgError::ReservedField {
                option: list[0].into(),
                field: field.into()
            }
        );
        assert!(
            error
                .to_string()
                .contains(&format!("engine_config.{field}")),
            "{error}"
        );
    }
    let (mut deployment, host) = fixture();
    deployment["engine_config"] = json!({"context_length": 8192, "accept_extra_args": true,
        "extra_args": ["--ctx-size", "32768", "--parallel", "4"]});
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(error.path, "engine_config.extra_args");
    assert!(error.detail.contains("context_length"), "{error}");
}

// T42 T14 (ADR 0029 §6, review focus 2): the `_` spelling of an alias of a
// reserved option, upper case and negative forms are reserved too.
#[test]
fn underscore_and_alias_spellings_are_reserved() {
    for list in [
        &["--n_gpu_layers", "20"][..],
        &["--n-gpu-layers", "20"],
        &["--gpu_layers", "all"],
        &["--webui"],
        &["--no_ui"],
        &["--no-slots"],
        &["--kv_unified"],
        &["--no-context-shift"],
        &["--CTX-SIZE", "4096"],
        &["--log_verbosity", "4"],
        &["--webui-mcp-proxy"],
        &["--embeddings"],
        &["--hf_repo_draft", "org/model"],
    ] {
        assert!(reserved_refusal(extra(list, &[], &[], &[])), "{list:?}");
    }
    let error = extra(&["--n_gpu_layers", "20"], &[], &[], &[]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("engine_config.llamacpp.n_gpu_layers"),
        "{error}"
    );
}

// T42 T14 (ADR 0029 §6): llama-server refuses `--name=value`, so Keystone
// refuses it at deploy time, saying so, for reserved and ordinary options.
#[test]
fn the_equals_spelling_is_refused() {
    for list in [&["--ctx-size=4096"][..], &["--cache-reuse=256"]] {
        let error = extra(list, &[], &[], &[]).unwrap_err();
        assert!(
            matches!(error, ProfileArgError::EqualsSpelling(_)),
            "{error}"
        );
        assert!(error.to_string().contains("llama.cpp refuses"), "{error}");
        assert!(
            validate_profile_args(Engine::Llamacpp, Default::default(), &args(list), false)
                .is_err()
        );
    }
}

// T42 T14 (ADR 0029 §6, review focus 3): ordinary options pass, beside a
// reserved one they share a prefix with; the other engines' prefix rule is
// not applied.
#[test]
fn cache_reuse_is_ordinary() {
    for list in [
        &["--cache-reuse", "256"][..],
        &["--spec-type", "ngram-mod"],
        &["--spec-type", "draft-mtp"],
        &["--override-tensor", "blk\\.[0-9]+\\.ffn_.*=CPU"],
        &["--reasoning-format", "none"],
        &["--reasoning", "off"],
        &["--flash-attn", "on"],
        &["--batch-size", "2048"],
        &["--ubatch_size", "512"],
        &["--chat-template", "chatml"],
        &["--load-mode", "mmap"],
        &["--cpu-moe"],
        &["--n-cpu-moe", "4"],
        &["--no-host"],
        &["--threads", "8"],
        &["--jinja"],
        &["--cache-prompt"],
    ] {
        extra(list, &[], &[], &[]).unwrap_or_else(|error| panic!("{list:?}: {error}"));
        validate_profile_args(Engine::Llamacpp, Default::default(), &args(list), false)
            .unwrap_or_else(|error| panic!("{list:?}: {error}"));
    }
    // One option, however it is spelled, is passed once.
    for (list, fixed) in [
        (&["--temp", "1", "--temp", "2"][..], &[][..]),
        (&["--no-warmup"], &["--warmup"]),
        (
            &[
                "--model-draft",
                "/d/a.gguf",
                "--spec-draft-model",
                "/d/b.gguf",
            ],
            &[],
        ),
    ] {
        let result = extra(list, &["--model-draft"], &["/d"], fixed);
        assert!(
            matches!(result, Err(ProfileArgError::Duplicate(_))),
            "{list:?} beside {fixed:?}: {result:?}"
        );
    }
}

// T42 T37 (ADR 0029 §6, §8): sensitive options need the host's approval by
// name (any spelling approves the option), and every path a path option's
// value names lies inside security.approved_paths; a repository id is not
// a path.
#[test]
fn sensitive_options_need_approval_and_approved_paths() {
    let drafts = ["/srv/drafts"];
    assert_eq!(
        extra(&["--model-draft", "/srv/drafts/d.gguf"], &[], &drafts, &[]),
        Err(ProfileArgError::Sensitive("--model-draft".into()))
    );
    for approval in ["--model-draft", "--spec-draft-model"] {
        for name in ["--model-draft", "--spec-draft-model", "--spec_draft_model"] {
            extra(&[name, "/srv/drafts/d.gguf"], &[approval], &drafts, &[])
                .unwrap_or_else(|error| panic!("{name} approved as {approval}: {error}"));
        }
    }
    for value in [
        "/srv/other/d.gguf",
        "/srv/drafts/../etc/d.gguf",
        "ggml-org/Qwen3-0.6B-GGUF",
        "d.gguf",
    ] {
        assert_eq!(
            extra(&["--model-draft", value], &["--model-draft"], &drafts, &[]),
            Err(ProfileArgError::PathNotApproved("--model-draft".into())),
            "{value}"
        );
    }
    let lora = ["/srv/lora"];
    for (name, value, admitted) in [
        ("--lora", "/srv/lora/a.gguf,/srv/lora/b.gguf", true),
        ("--lora", "/srv/lora/a.gguf,/etc/b.gguf", false),
        ("--lora", "\"/srv/lora/a.gguf\"", false),
        (
            "--lora-scaled",
            "/srv/lora/a.gguf:0.5,/srv/lora/b.gguf:1",
            true,
        ),
        ("--lora-scaled", "/srv/lora/a.gguf:0.5,/etc/b.gguf:1", false),
        ("--lora-scaled", "/srv/lora/a.gguf", false),
        ("--control-vector", "/srv/lora/v.gguf,/tmp/v.gguf", false),
        ("--control-vector-scaled", "/srv/lora/v.gguf:0.8", true),
        ("--chat-template-file", "/srv/lora/t.jinja", true),
        ("--grammar-file", "/tmp/g.gbnf", false),
        ("--json-schema-file", "/srv/lora/s.json", true),
        ("--lookup-cache-static", "/srv/lora/l.bin", true),
        ("--lookup-cache-static", "/var/tmp/l.bin", false),
        ("--media-path", "/srv/lora/media", true),
    ] {
        assert_eq!(
            extra(&[name, value], &[name], &lora, &[]).is_ok(),
            admitted,
            "{name} {value}"
        );
        assert_eq!(
            extra(&[name, value], &[], &lora, &[]),
            Err(ProfileArgError::Sensitive(name.into())),
            "{name} unapproved"
        );
    }
    assert_eq!(
        sensitivity(Engine::Llamacpp, "--video-ffmpeg-dir"),
        Some(Sensitivity::Code)
    );
    extra(
        &["--video-ffmpeg-dir", "/opt/ff/bin"],
        &["--video-ffmpeg-dir"],
        &[],
        &[],
    )
    .unwrap();
    // The name shapes still catch an unlisted path or configuration option.
    assert!(matches!(
        extra(&["--ui-config-file", "/tmp/c.json"], &[], &[], &[]),
        Err(ProfileArgError::Sensitive(_))
    ));
    // The host writes its own arguments: no approval needed there.
    validate_profile_args(
        Engine::Llamacpp,
        Default::default(),
        &args(&["--model-draft", "/anywhere/d.gguf"]),
        false,
    )
    .unwrap();
}

// T42 T37 (ADR 0029 §6): the built-in agent surface, the engine key, model
// sources and RPC are reserved: listing them in approved_options does not
// admit them.
#[test]
fn forbidden_options_are_refused_even_when_approved() {
    for list in [
        &["--tools", "all"][..],
        &["--agent"],
        &["--api-key", "k"],
        &["--hf-repo", "org/model"],
        &["--rpc", "10.0.0.2:50052"],
    ] {
        assert!(
            reserved_refusal(extra(list, &[list[0]], &["/"], &[])),
            "{list:?}"
        );
    }
}

// T42 T14 (ADR 0029 §6): the tables name real llama-server 0.6.0 options,
// and an option reserved or sensitive in one spelling is so in all of them.
#[test]
fn the_tables_cover_every_spelling_of_their_options() {
    let known: BTreeSet<&str> = options().into_iter().flatten().collect();
    let tables: Vec<&[&str]> = RESERVED_RENDERED
        .iter()
        .chain(RESERVED_NEVER_RENDERED)
        .copied()
        .chain(SENSITIVE.iter().map(|(row, _)| *row))
        .collect();
    for row in &tables {
        for name in *row {
            assert!(known.contains(name), "{name} is not a llama-server option");
        }
    }
    for option in options() {
        let classes: BTreeSet<String> = option
            .iter()
            .map(|name| {
                if reserved_refusal(extra(&[name], &[], &[], &[])) {
                    "reserved".to_owned()
                } else {
                    format!("{:?}", sensitivity(Engine::Llamacpp, name))
                }
            })
            .collect();
        assert_eq!(classes.len(), 1, "{option:?} is classed {classes:?}");
        let row = tables.iter().find(|row| row.contains(&option[0]));
        if let Some(row) = row {
            assert_eq!(
                row.iter().collect::<BTreeSet<_>>(),
                option.iter().collect::<BTreeSet<_>>(),
                "{option:?}"
            );
        }
    }
}

// T42 (ADR 0029 §6): host-fixed arguments follow the same exact-name policy.
#[test]
fn host_fixed_arguments_follow_the_exact_name_policy() {
    let mut spec = spec(false);
    spec.args = args(&["--threads", "8", "--cache-reuse", "256"]);
    check_profile("llamacpp", &profile_document(&spec)).unwrap();
    spec.args = args(&["--api_key", "k"]);
    let error = check_profile("llamacpp", &profile_document(&spec)).unwrap_err();
    assert_eq!(error.path, "runtime_profiles.args");
}

// T42 T37 (ADR 0029 §2, §6): a system config.ini under the root is named in
// the refusal; without one there is none.
#[test]
fn the_system_config_file_is_named() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(system_config_refusal(dir.path()), None);
    let file = system_config_file(dir.path());
    assert_eq!(file, dir.path().join("etc/llama.cpp/config.ini"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("/nonexistent", &file).unwrap();
    let refusal = system_config_refusal(dir.path()).expect("even a dangling link counts");
    assert!(refusal.contains(&file.display().to_string()), "{refusal}");
}

fn fixture() -> (Value, Value) {
    let all: Value = serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let (mut deployment, mut host) = (all["deployment"].clone(), all["host"].clone());
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = "llamacpp".into();
    profile["executable"] = "/opt/llama.cpp/bin/llama-server".into();
    profile["build_fingerprint"] = "0.6.0+d812350".into();
    profile["args"] = json!([]);
    profile["security"]["deep_park"] = "disabled".into();
    profile["security"]["approved_paths"] = json!(["/srv/drafts"]);
    deployment["residency"] = "restart_only".into();
    deployment["engine_config"] = json!({"context_length": 8192});
    (deployment, host)
}

fn llamacpp(
    effective: &keystone_config::effective::EffectiveDeployment,
) -> &keystone_domain::launch::LlamacppLaunchSettings {
    match &effective.engine_config {
        LaunchSettings::Llamacpp(settings) => settings,
        other => panic!("llama.cpp settings, not {other:?}"),
    }
}

const GIB: i64 = 1 << 30;

/// ADR 0029 §9: what a host measured beside `weights` bytes of a 32-layer,
/// 8-KV-head, 128-wide model trained at 32768 tokens.
fn measured(weights: i64) -> CheckpointFacts {
    let values = 32 * 8 * 128;
    CheckpointFacts {
        weights_bytes: Some(weights),
        gguf: Some(GgufFacts {
            weights_bytes: weights,
            training_context: Some(32768),
            kv: GgufKv::Attention(GgufKvShape {
                layers: 32,
                k_values: values,
                v_values: values,
                v_values_padded: values,
            }),
        }),
        ..CheckpointFacts::default()
    }
}

/// ADR 0029 §9 (ADR 0014 §7): a llama.cpp deployment resolves once a host
/// has measured its checkpoint.
fn resolve(
    deployment: &Value,
    host: &Value,
) -> Result<keystone_config::effective::EffectiveDeployment, keystone_config::ConfigError> {
    resolve_effective_with_checkpoint(deployment, host, measured(0))
}

// T42 T14 (ADR 0029 §1, §5): a deployment resolves restart-only with
// Keystone's defaults named as such, and its snapshot re-resolves to itself.
#[test]
fn a_llamacpp_deployment_resolves_with_its_defaults() {
    let (mut deployment, mut host) = fixture();
    let effective = resolve(&deployment, &host).unwrap();
    let settings = llamacpp(&effective);
    assert_eq!(settings.common.context_length, Some(8192));
    assert_eq!(settings.common.kv_cache_dtype.as_deref(), Some("f16"));
    assert_eq!(settings.n_gpu_layers, LlamacppGpuLayers::All);
    assert_eq!(settings.slots(), 4);
    for field in ["kv_cache_dtype", "llamacpp.n_gpu_layers"] {
        assert_eq!(
            settings.provenance.get(field),
            Some(&SettingSource::KeystoneDefault),
            "{field}"
        );
    }
    // ADR 0029 §9: beside declared resources, the reservation less the
    // weights bounds the KV.
    assert_eq!(settings.memory.kv_cache_bytes, 8 * GIB);
    let text = serde_json::to_string(&effective).unwrap();
    assert!(text.contains("\"engine\":\"llamacpp\""), "{text}");
    assert_eq!(decode_effective_snapshot(&text).unwrap(), effective);
    // Declared values are kept, and restated by the snapshot.
    deployment["engine_config"] = json!({"context_length": 15000, "max_concurrent_requests": 2,
        "kv_cache_dtype": "q8_0", "llamacpp": {"n_gpu_layers": 20,
        "gguf_file": "Q4_K_M/model-00001-of-00002.gguf", "mmproj_file": "mmproj-F16.gguf"}});
    let declared = resolve(&deployment, &host).unwrap();
    let settings = llamacpp(&declared);
    assert_eq!(settings.n_gpu_layers, LlamacppGpuLayers::Count(20));
    assert_eq!(settings.slots(), 2);
    assert_eq!(settings.common.kv_cache_dtype.as_deref(), Some("q8_0"));
    assert!(!settings.provenance.contains_key("kv_cache_dtype"));
    let text = serde_json::to_string(&declared).unwrap();
    assert_eq!(decode_effective_snapshot(&text).unwrap(), declared);
    assert_ne!(declared.recipe_fingerprint, effective.recipe_fingerprint);
    // ADR 0029 §1: a profile that would allow deep parking still defaults
    // a llama.cpp deployment to restart_only.
    host["runtime_profiles"]["local"]["security"]["deep_park"] = "enabled".into();
    deployment.as_object_mut().unwrap().remove("residency");
    let defaulted = resolve(&deployment, &host).unwrap();
    assert_eq!(
        defaulted.residency,
        keystone_config::effective::Residency::RestartOnly
    );
}

// T42 (ADR 0029 §5, plan ruling 3): the slots are the declared count or 4,
// with that source, in status and `validate config` alike, and they are the
// load read's running limit.
#[test]
fn the_slots_are_shown_with_their_source() {
    let (mut deployment, host) = fixture();
    for (declared, count, source, running) in [
        (None, 4, StreamsSource::Default, MaxRunningSource::Default),
        (
            Some(2),
            2,
            StreamsSource::Declared,
            MaxRunningSource::Declared,
        ),
    ] {
        deployment["engine_config"] = json!({"context_length": 8192});
        if let Some(declared) = declared {
            deployment["engine_config"]["max_concurrent_requests"] = json!(declared);
        }
        let effective = resolve(&deployment, &host).unwrap();
        for (fit, remote) in [
            (fit_for_effective(&effective), false),
            (fit_on_remote_host(&effective), true),
        ] {
            assert_eq!(fit.tokens, Some(8192));
            let streams = fit.streams.clone().expect("llama.cpp slots");
            assert_eq!((streams.count, streams.source), (Some(count), source));
            let limit = max_running_for_effective(&effective, &fit, remote);
            assert_eq!((limit.count, limit.source), (Some(count), running));
        }
    }
}

// T42 (ADR 0029 §5): context_length is required; the cache type is one of
// llama.cpp's; the common fields llama.cpp has no flag for are refused
// naming their path; deep and host_backed are capability_missing.
#[test]
fn llamacpp_resolution_refuses_what_llama_cpp_cannot_do() {
    let (mut deployment, host) = fixture();
    deployment["engine_config"] = json!({});
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(
        (error.code, error.path.as_str()),
        (
            ConfigErrorCode::MissingRequired,
            "engine_config.context_length"
        )
    );
    deployment["engine_config"] = json!({"context_length": 8192, "kv_cache_dtype": "fp8"});
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(error.path, "engine_config.kv_cache_dtype");
    assert!(
        error.detail.contains("q8_0") && error.detail.contains("iq4_nl"),
        "{error}"
    );
    for (field, value) in [
        ("dtype", json!("bfloat16")),
        ("quantization", json!("awq")),
        ("cuda_graphs", json!(false)),
        ("trust_remote_code", json!(true)),
        ("language_model_only", json!(true)),
    ] {
        deployment["engine_config"] = json!({"context_length": 8192});
        deployment["engine_config"][field] = value;
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, format!("engine_config.{field}"), "{error}");
        assert!(error.detail.contains("llama.cpp"), "{error}");
    }
    deployment["engine_config"] = json!({"context_length": 8192, "language_model_only": false,
        "trust_remote_code": false});
    resolve(&deployment, &host).unwrap();
    for residency in ["deep", "host_backed"] {
        deployment["residency"] = residency.into();
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.code, ConfigErrorCode::UnsupportedCombination);
        assert!(error.detail.contains("capability_missing"), "{error}");
    }
    deployment["residency"] = "restart_only".into();
    // A window times the slots that llama.cpp's context cannot hold.
    deployment["engine_config"] =
        json!({"context_length": 1_000_000_000, "max_concurrent_requests": 4});
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(error.path, "engine_config.context_length");
    // Another family's block, and llama.cpp's on another family.
    deployment["engine_config"] = json!({"context_length": 8192, "tensorfold": {"thinking": true}});
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(error.path, "engine_config.tensorfold");
    let all: Value = serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let mut vllm = all["deployment"].clone();
    vllm["engine_config"]["llamacpp"] = json!({"n_gpu_layers": 10});
    let error = resolve_effective(&vllm, &all["host"]).unwrap_err();
    assert_eq!(error.path, "engine_config.llamacpp");
    // `n_gpu_layers` is a count or `all`.
    deployment["engine_config"] =
        json!({"context_length": 8192, "llamacpp": {"n_gpu_layers": "most"}});
    assert!(resolve_effective(&deployment, &host).is_err());
}

// T42 (ADR 0029 §9): declared resources need nothing derived, offline too;
// the measured GGUF weights are taken from the declared reservation, which
// must hold them and the cache the header fixes. Unmeasured, the revision is
// provisional.
#[test]
fn declared_llamacpp_resources_bound_the_kv_cache() {
    let (mut deployment, host) = fixture();
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(
        (error.code, error.path.as_str()),
        (ConfigErrorCode::NotMaterializable, "engine_config.memory")
    );
    for offline in [
        json!({"runtime_profile": "llamacpp"}),
        json!({"engine_config": {"llamacpp": {}}}),
    ] {
        validate_declared_resources(&offline).unwrap();
    }
    let effective =
        resolve_effective_with_checkpoint(&deployment, &host, measured(2 * GIB)).unwrap();
    assert_eq!(llamacpp(&effective).memory.kv_cache_bytes, 6 * GIB);
    let error =
        resolve_effective_with_checkpoint(&deployment, &host, measured(9 * GIB)).unwrap_err();
    assert_eq!(error.path, "resources");
    // A declared KV cache is kept as declared where it holds the 4 GiB the
    // header fixes for 8192 tokens in 4 slots, and refused below it.
    deployment["engine_config"]["memory"] = json!({"kv_cache": "5GiB"});
    let effective = resolve(&deployment, &host).unwrap();
    assert_eq!(llamacpp(&effective).memory.kv_cache_bytes, 5 * GIB);
    deployment["engine_config"]["memory"] = json!({"kv_cache": "1GiB"});
    let error = resolve(&deployment, &host).unwrap_err();
    assert_eq!(error.path, "engine_config.memory.kv_cache");
}

// T42 T37 (ADR 0029 §6): LLAMA_ARG_*, LLAMA_API_KEY, LLAMA_SERVER_SLOTS_DEBUG,
// LLAMA_CACHE and XDG_CONFIG_HOME in a profile or deployment `env` are
// refused, even when approved_env lists them.
#[test]
fn hidden_inputs_in_the_environment_are_refused() {
    for name in [
        "LLAMA_ARG_CTX_SIZE",
        "LLAMA_ARG_CONNECT",
        "LLAMA_ARG_CONNECT_CODE",
        "LLAMA_ARG_MODELS_MEMORY_MARGIN",
        "LLAMA_API_KEY",
        "LLAMA_SERVER_SLOTS_DEBUG",
        "LLAMA_CACHE",
        "XDG_CONFIG_HOME",
        "llama_arg_n_parallel",
    ] {
        let (deployment, mut host) = fixture();
        host["runtime_profiles"]["local"]["env"] = json!({ name: "1" });
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, "runtime_profiles.env", "{name}");
        assert_eq!(error.detail, format!("engine_env_reserved:{name}"));

        let (mut deployment, mut host) = fixture();
        host["runtime_profiles"]["local"]["security"]["approved_env"] =
            json!(["LLAMA_*", "XDG_CONFIG_HOME", "LLAMA_ARG_CTX_SIZE"]);
        deployment["engine_config"]["env"] = json!({ name.to_ascii_uppercase(): "1" });
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, "engine_config.env", "{name}");
        assert!(error.detail.starts_with("engine_env_reserved:"), "{error}");
    }
    let mut spec = spec(false);
    spec.env = [("LLAMA_ARG_CTX_SIZE".to_owned(), "4096".to_owned())].into();
    let error = check_profile("llamacpp", &profile_document(&spec)).unwrap_err();
    assert_eq!(error.path, "runtime_profiles.env");
    // Another engine's environment is not llama.cpp's business.
    let all: Value = serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let mut host = all["host"].clone();
    host["runtime_profiles"]["local"]["env"] = json!({"XDG_CONFIG_HOME": "/x"});
    resolve_effective(&all["deployment"], &host).unwrap();
}

// T42 T37 (ADR 0029 §6, SPEC §8.2): the variables llama-server reads in place
// of the leased port and routes (AIP_*), of a reserved option
// (MTMD_BACKEND_DEVICE for --mmproj-device, HF_TOKEN for --hf-token), of
// router mode (LLAMA_SERVER_*) or of the device choice are refused in a
// profile `env`, and in a deployment `env` even when approved_env lists them.
#[test]
fn listener_device_and_router_overrides_in_the_environment_are_refused() {
    for name in [
        "AIP_MODE",
        "AIP_HTTP_PORT",
        "AIP_HEALTH_ROUTE",
        "AIP_PREDICT_ROUTE",
        "MTMD_BACKEND_DEVICE",
        "HF_TOKEN",
        "LLAMA_SERVER_ROUTER_PORT",
        "LLAMA_SERVER_CHILD_MODE",
        "GGML_CUDA_DEVICES",
        "GGML_CUDA_ENABLE_UNIFIED_MEMORY",
        "GGML_VK_VISIBLE_DEVICES",
        "GGML_BACKEND_PATH",
        "ONEAPI_DEVICE_SELECTOR",
        "mtmd_backend_device",
        "LLAMA_ARG_SHARD",
        "LLAMA_ARG_MOE_CACHE_CPU_SHARE",
        "LLAMA_ARG_ALLOW_UNAUTHENTICATED_TOOLS",
        "LLAMA_ARG_MEDIA_ALLOW_PRIVATE_URLS",
        "LLAMA_ARG_UI_AGENT",
        "LLAMA_ARG_UI_MCP_PROXY_ALLOW_PRIVATE_URLS",
        "LLAMA_SERVER_CHILD_ROLE",
        "LLAMA_SERVER_DEBUG_PROXY_ALLOW_PRIVATE",
        "LLAMA_MOE_CACHE_TRACE",
        "LLAMA_MOE_RANDOM_ROUTING",
        "LLAMA_MOE_AMAX_SKIP",
        "GGML_HEXAGON_LIBHTP_DIR",
        "GGML_OPENVINO_NPUW_DUMP_IO",
        "GGML_OPENVINO_DEVICE",
        "HF_HUB_CACHE",
        "HF_HOME",
        "MODEL_ENDPOINT",
        "http_proxy",
        "MTMD_DEBUG_EMBEDDINGS",
    ] {
        let (deployment, mut host) = fixture();
        host["runtime_profiles"]["local"]["env"] = json!({ name: "1" });
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, "runtime_profiles.env", "{name}");
        assert_eq!(error.detail, format!("engine_env_reserved:{name}"));

        let upper = name.to_ascii_uppercase();
        let (mut deployment, mut host) = fixture();
        host["runtime_profiles"]["local"]["security"]["approved_env"] =
            json!(["AIP_*", "LLAMA_SERVER_*", "GGML_*", upper]);
        deployment["engine_config"]["env"] = json!({ upper.clone(): "1" });
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, "engine_config.env", "{name}");
        assert_eq!(error.detail, format!("engine_env_reserved:{upper}"));
    }
    // An approved tuning variable still reaches the engine.
    let (mut deployment, mut host) = fixture();
    host["runtime_profiles"]["local"]["security"]["approved_env"] = json!(["GGML_*"]);
    deployment["engine_config"]["env"] = json!({"GGML_CUDA_NO_PINNED": "1"});
    resolve(&deployment, &host).unwrap();
}

// T42 (ADR 0029 §9): `gguf_file` and `mmproj_file` are relative `.gguf`
// paths inside the checkpoint.
#[test]
fn checkpoint_files_stay_inside_the_checkpoint() {
    let (mut deployment, host) = fixture();
    for field in ["gguf_file", "mmproj_file"] {
        for value in ["../x.gguf", "/srv/models/x.gguf", "a/./x.gguf", "x.bin", ""] {
            deployment["engine_config"] = json!({"context_length": 8192});
            deployment["engine_config"]["llamacpp"] = json!({ field: value });
            let error = resolve_effective(&deployment, &host).unwrap_err();
            assert_eq!(
                error.path,
                format!("engine_config.llamacpp.{field}"),
                "{value}"
            );
        }
    }
}

fn touch(root: &Path, files: &[&str]) {
    for file in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"GGUF").unwrap();
    }
}

// T42 (ADR 0029 §9, review focus 4): the GGUF a launch renders: the one
// model file, the first shard of the one split set, or the file
// `gguf_file` names; several quantizations without it are refused naming
// each; a projector is never the model.
#[test]
fn several_gguf_candidates_need_gguf_file() {
    let one = tempfile::tempdir().unwrap();
    touch(
        one.path(),
        &["model-Q4_K_M.gguf", "mmproj-F16.gguf", "README.md"],
    );
    let pick = pick_gguf(one.path(), None).unwrap();
    assert_eq!(pick.file, Path::new("model-Q4_K_M.gguf"));
    assert_eq!(pick.files, [PathBuf::from("model-Q4_K_M.gguf")]);
    assert_eq!(
        projector_file(one.path(), "mmproj-F16.gguf").unwrap(),
        Path::new("mmproj-F16.gguf")
    );
    assert!(projector_file(one.path(), "absent.gguf").is_err());
    assert!(pick_gguf(one.path(), Some("mmproj-F16.gguf")).is_err());

    let split = tempfile::tempdir().unwrap();
    touch(
        split.path(),
        &[
            "Q8_0/m-00002-of-00003.gguf",
            "Q8_0/m-00001-of-00003.gguf",
            "Q8_0/m-00003-of-00003.gguf",
        ],
    );
    let pick = pick_gguf(split.path(), None).unwrap();
    assert_eq!(pick.file, Path::new("Q8_0/m-00001-of-00003.gguf"));
    assert_eq!(pick.files.len(), 3);
    let error = pick_gguf(split.path(), Some("Q8_0/m-00002-of-00003.gguf")).unwrap_err();
    assert!(error.contains("Q8_0/m-00001-of-00003.gguf"), "{error}");
    std::fs::remove_file(split.path().join("Q8_0/m-00003-of-00003.gguf")).unwrap();
    assert!(pick_gguf(split.path(), None)
        .unwrap_err()
        .contains("missing shards"));

    let two = tempfile::tempdir().unwrap();
    touch(two.path(), &["m-Q4_K_M.gguf", "m-Q8_0.gguf"]);
    let error = pick_gguf(two.path(), None).unwrap_err();
    assert!(
        error.contains("`m-Q4_K_M.gguf`") && error.contains("`m-Q8_0.gguf`"),
        "{error}"
    );
    assert!(
        error.contains("engine_config.llamacpp.gguf_file"),
        "{error}"
    );
    assert_eq!(
        pick_gguf(two.path(), Some("m-Q8_0.gguf")).unwrap().file,
        Path::new("m-Q8_0.gguf")
    );
    assert!(pick_gguf(two.path(), Some("m-Q2_K.gguf")).is_err());
    assert!(pick_gguf(two.path(), Some("../m-Q8_0.gguf")).is_err());

    let none = tempfile::tempdir().unwrap();
    touch(none.path(), &["mmproj-F16.gguf", "config.json"]);
    assert!(pick_gguf(none.path(), None)
        .unwrap_err()
        .contains("no GGUF"));
}

// T42 T51: explicit off survives snapshot reconstruction and never silently
// overrides an enabling host argument or duplicates an existing disable alias.
#[test]
fn explicit_no_speculation_keeps_llamacpp_plain() {
    let (mut deployment, mut host) = fixture();
    deployment["speculation"] = json!("off");
    let effective = resolve(&deployment, &host).unwrap();
    assert!(effective
        .profile
        .args
        .windows(2)
        .any(|pair| pair == ["--spec-type", "none"]));
    let frozen = serde_json::to_string(&effective).unwrap();
    assert_eq!(
        keystone_config::effective::decode_effective_snapshot(&frozen).unwrap(),
        effective
    );
    for alias in ["--spec-type", "--spec_type"] {
        host["runtime_profiles"]["local"]["args"] = json!([alias, "none"]);
        let effective = resolve(&deployment, &host).unwrap();
        assert_eq!(
            effective.profile.args,
            vec![alias.to_owned(), "none".to_owned()]
        );
        for kind in [
            "draft-mtp",
            "draft-dflash",
            "draft-dspark",
            "draft-dflash2",
            "draft-lilicorr",
            "ngram-cache",
            "none,draft-mtp",
        ] {
            host["runtime_profiles"]["local"]["args"] = json!([alias, kind]);
            assert_eq!(resolve(&deployment, &host).unwrap_err().path, "speculation");
        }
    }
}

// T42 T47: the typed FP8 name resolves and survives the frozen launch contract;
// old cache names and the default f16 remain unchanged.
#[test]
fn fp8_cache_resolves_with_its_exact_upstream_name() {
    let (mut deployment, mut host) = fixture();
    host["runtime_profiles"]["local"]["build_fingerprint"] = json!("1.1.0+17152752");
    deployment["engine_config"]["kv_cache_dtype"] = json!("f8_e4m3");
    let effective = resolve(&deployment, &host).unwrap();
    assert_eq!(
        llamacpp(&effective).common.kv_cache_dtype.as_deref(),
        Some("f8_e4m3")
    );
    assert_eq!(
        decode_effective_snapshot(&serde_json::to_string(&effective).unwrap()).unwrap(),
        effective
    );
}

// T42 T14 T21: the source audit records each new/renamed/removed native input.
// Refused inputs cannot be approved; ordinary tuning still needs host approval.
#[test]
fn audited_environment_inputs_have_deliberate_ownership() {
    let audit: Value =
        serde_json::from_str(include_str!("fixtures/llama-server-1.x-env.json")).unwrap();
    for group in audit["groups"].as_array().unwrap() {
        let policy = group["policy"].as_str().unwrap();
        if !matches!(policy, "refused" | "approved") {
            continue;
        }
        for name in group["names"].as_array().unwrap() {
            let name = name.as_str().unwrap();
            assert_eq!(
                keystone_config::llamacpp::refused_env_name(name),
                policy == "refused",
                "{name} ({})",
                group["source"]
            );
            if policy == "approved" {
                let (mut deployment, mut host) = fixture();
                host["runtime_profiles"]["local"]["security"]["approved_env"] = json!([name]);
                deployment["engine_config"]["env"] = json!({ name: "1" });
                resolve(&deployment, &host).unwrap_or_else(|error| panic!("{name}: {error}"));
            }
        }
    }
}

// T42 T14 T26: only placement without a declared budget is refused offline.
// The classifier is the same one that already prevents automatic GGUF sizing.
#[test]
fn placement_without_a_budget_names_the_option_and_both_remedies() {
    use keystone_config::llamacpp::check_split_memory;
    for list in [
        &["--cpu-moe"][..],
        &["--CPU_MOE"],
        &["--n-cpu-moe", "4"],
        &["--n_cpu_moe", "0"],
        &["--n-cpu-ffn", "4"],
        &["--N_CPU_FFN", "0"],
        &["--no-kv-offload"],
        &["--no_kv_offload"],
        &["--override-tensor", "exps=CPU"],
        &["--override_tensor", "a=CUDA0,b=CPU"],
        &["--override-tensor", "exps=CUDA0"],
    ] {
        let document = json!({"engine_config": {"extra_args": list}});
        for (document, fixed, path) in [
            (&document, vec![], "engine_config.extra_args"),
            (&json!({}), args(list), "runtime_profile.args"),
        ] {
            let error = check_split_memory(document, Engine::Llamacpp, &fixed).unwrap_err();
            assert_eq!(error.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
            assert_eq!(error.path, path);
            let option = list[0].to_ascii_lowercase().replace('_', "-");
            for part in [
                option.as_str(),
                "declare engine_config.memory.request",
                "engine_config.memory.kv_cache",
                "or resources",
                "whole-model GPU accounting",
                "keystone engine add --custom",
                "resources.gpu",
                "resources.ram",
            ] {
                assert!(error.detail.contains(part), "{list:?}: {error}");
            }
            check_split_memory(document, Engine::Custom, &fixed).unwrap();
            check_split_memory(document, Engine::Vllm, &fixed).unwrap();
        }
    }
    for layers in [0, 20, 999] {
        let document = json!({"engine_config": {"llamacpp": {"n_gpu_layers": layers}}});
        let error = check_split_memory(&document, Engine::Llamacpp, &[]).unwrap_err();
        assert_eq!(error.path, "engine_config.llamacpp.n_gpu_layers");
        assert_eq!(error.detail.contains("CPU-only"), layers == 0);
        assert!(!error.detail.contains("requests a CPU/GPU memory split"));
    }
}

// T42 T26: a declared budget never gains an offline rejection. These options
// may work on unified memory, or while the whole model still fits the card.
#[test]
fn declared_placement_budgets_are_never_refused_offline() {
    use keystone_config::llamacpp::{check_split_memory, split_memory_warning};
    for placement in [
        json!({"extra_args": ["--cpu-moe"]}),
        json!({"extra_args": ["--no-kv-offload"]}),
        json!({"extra_args": ["--override-tensor", "exps=CPU"]}),
        json!({"llamacpp": {"n_gpu_layers": 0}}),
        json!({"llamacpp": {"n_gpu_layers": 20}}),
    ] {
        for budget in [
            json!({"engine_config": {"memory": {"request": "7GiB"}}}),
            json!({"engine_config": {"memory": {"kv_cache": "1GiB"}}}),
            json!({"resources": {"gpu": "7GiB", "ram": "12GiB"}}),
        ] {
            let mut document = budget;
            let config = document
                .as_object_mut()
                .unwrap()
                .entry("engine_config")
                .or_insert_with(|| json!({}));
            config
                .as_object_mut()
                .unwrap()
                .extend(placement.as_object().unwrap().clone());
            check_split_memory(&document, Engine::Llamacpp, &[]).unwrap();
            let note = split_memory_warning(&document, Engine::Llamacpp, &[]).unwrap();
            assert!(note.contains("whole model"), "{note}");
            assert!(note.contains("only through `resources.ram`"), "{note}");
            assert!(note.contains("Unified memory"), "{note}");
        }
    }
}

// T42 T14: no new syntax or placement class is introduced. In particular,
// compute/projector and draft-placement flags alone previously derived.
#[test]
fn ordinary_options_and_invalid_syntax_keep_their_existing_policy() {
    use keystone_config::llamacpp::{check_split_memory, split_memory_warning};
    for list in [
        &[][..],
        &["--cache-reuse", "256"],
        &["--spec-type", "ngram-mod"],
        &["--no-op-offload"],
        &["--no-mmproj-offload"],
        &["--cpu-moe-draft"],
        &["--n-cpu-moe-draft", "4"],
        &["--override-tensor-draft", "exps=CPU"],
        &["--spec-draft-ngl", "0"],
    ] {
        let document = json!({"engine_config": {"extra_args": list}});
        check_split_memory(&document, Engine::Llamacpp, &[]).unwrap();
        assert!(split_memory_warning(&document, Engine::Llamacpp, &[]).is_none());
    }
    for list in [
        &["-cmoe"][..],
        &["-ncmoe", "4"],
        &["-ncffn", "4"],
        &["-nkvo"],
        &["-ot", "exps=CPU"],
        &["-ngl", "0"],
    ] {
        let document = json!({"engine_config": {"extra_args": list}});
        check_split_memory(&document, Engine::Llamacpp, &[]).unwrap();
        assert!(extra(list, &[], &[], &[]).is_err());
    }
    for list in [
        &["--cpu-moe=true"][..],
        &["--n-cpu-moe=4"],
        &["--override-tensor=exps=CPU"],
    ] {
        assert!(extra(list, &[], &[], &[]).is_err());
    }
    for value in [json!("all"), json!(0), json!(999)] {
        serde_json::from_value::<LlamacppGpuLayers>(value).unwrap();
    }
    for value in [json!("auto"), json!(-1), json!("20")] {
        assert!(serde_json::from_value::<LlamacppGpuLayers>(value).is_err());
    }
}

// T03 T42 T26: strict parsing must also read stored source and launch plans.
// Only a new-deployment entry point performs the offline placement check.
#[test]
fn strict_parsing_does_not_apply_new_deployment_placement_rules() {
    use keystone_config::{llamacpp::check_split_memory, parse_strict_value, ConfigKind};
    for config in [
        json!({"extra_args": ["--cpu-moe"]}),
        json!({"llamacpp": {"n_gpu_layers": 0}}),
        json!({"llamacpp": {"n_gpu_layers": 20}}),
    ] {
        let document = json!({
            "name": "placement-test", "engine": "llamacpp",
            "model": "/srv/models/model", "engine_config": config
        });
        let parsed = parse_strict_value(ConfigKind::Deployment, document).unwrap();
        assert_eq!(
            check_split_memory(&parsed, Engine::Llamacpp, &[])
                .unwrap_err()
                .code,
            ConfigErrorCode::LlamacppSplitMemoryUnsupported
        );
    }
}

// T03 T14 T42: an exact installation name takes precedence over a family;
// host-fixed placement is checked before pinning just like deployment args.
#[test]
fn offline_host_check_resolves_named_profiles_and_custom_name_precedence() {
    use keystone_config::llamacpp::check_split_memory_on_host;
    let (_, mut host) = fixture();
    host["runtime_profiles"]["local"]["args"] = json!(["--cpu-moe"]);
    for requested in ["local", "llamacpp"] {
        let document = json!({"engine": requested});
        let error = check_split_memory_on_host(&document, &host).unwrap_err();
        assert_eq!(error.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
        assert_eq!(error.path, "runtime_profile.args");
    }
    host["runtime_profiles"]["llamacpp"] = json!({"engine": "custom", "args": []});
    let document = json!({
        "engine": "llamacpp", "engine_config": {"llamacpp": {"n_gpu_layers": 0}}
    });
    check_split_memory_on_host(&document, &host).unwrap();
    let error = check_split_memory_on_host(&document, &json!({})).unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
}

// T03 T14 T42 T26: every published built-in llama.cpp example still parses
// and resolves with the same declared launch options; files are not rewritten.
#[test]
fn published_llamacpp_examples_keep_their_full_gpu_contract() {
    use keystone_config::{parse_document, parse_strict_value, ConfigKind};
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples");
    let (_, host) = fixture();
    let mut checked = 0;
    for entry in std::fs::read_dir(examples).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "yaml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let raw = parse_document(&text).unwrap();
        let engine = raw.get("engine").or_else(|| raw.get("runtime_profile"));
        if engine.and_then(Value::as_str) != Some("llamacpp") {
            continue;
        }
        let document = parse_strict_value(ConfigKind::Deployment, raw)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let effective = resolve_effective_with_checkpoint(&document, &host, measured(2 * GIB))
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert_eq!(llamacpp(&effective).n_gpu_layers, LlamacppGpuLayers::All);
        assert!(
            keystone_config::llamacpp::split_memory_warning(&document, Engine::Llamacpp, &[])
                .is_none()
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "the published llama.cpp examples must be exercised"
    );
}

// Issue #474: `model.draft` (local or Hugging Face) and optional
// `engine_config.llamacpp.draft_gguf_file` are supported for llama.cpp,
// while conflicting `--model-draft` / `--spec-draft-model` arguments and
// invalid or orphaned `draft_gguf_file` values are rejected.
#[test]
fn llamacpp_accepts_model_draft_and_draft_gguf_file_and_rejects_conflicts() {
    use keystone_config::effective::decode_effective_snapshot;
    use keystone_config::{parse_strict_value, ConfigKind};

    let (mut base_deployment, mut host) = fixture();
    base_deployment.as_object_mut().unwrap().remove("resources");
    host["model_sources"] = json!({"huggingface": "allowed"});

    // 1. Local `model.draft` resolves without approved_options or approved_paths.
    let mut local_draft = base_deployment.clone();
    local_draft["model"]["draft"] = json!({"type": "local", "path": "draft-dir"});
    local_draft["engine_config"] = json!({
        "context_length": 8192,
        "memory": {"kv_cache": "5GiB"},
        "llamacpp": {"draft_gguf_file": "Q8_0/draft-00001-of-00002.gguf"},
        "accept_extra_args": true,
        "extra_args": ["--spec-type", "draft-dflash2"],
    });
    let parsed = parse_strict_value(ConfigKind::Deployment, local_draft.clone()).unwrap();
    let effective = resolve_effective_with_checkpoint(&parsed, &host, measured(4 * GIB)).unwrap();
    assert_eq!(
        effective
            .model
            .draft
            .as_ref()
            .and_then(|d| d.resolved_path.as_deref()),
        Some("/srv/models/draft-dir")
    );
    assert_eq!(
        llamacpp(&effective).draft_gguf_file.as_deref(),
        Some("Q8_0/draft-00001-of-00002.gguf")
    );
    // Snapshot round-trip preserves `draft_gguf_file`.
    let frozen = serde_json::to_string(&effective).unwrap();
    assert_eq!(decode_effective_snapshot(&frozen).unwrap(), effective);

    // 2. Hugging Face pinned `model.draft` resolves cleanly into the sources store.
    let mut hf_draft = base_deployment.clone();
    let rev = "a".repeat(40);
    hf_draft["model"]["draft"] = json!({
        "type": "huggingface",
        "repo": "example-org/example-drafter-gguf",
        "revision": rev,
        "files": ["drafter-Q8_0.gguf"],
    });
    hf_draft["engine_config"] = json!({
        "context_length": 8192,
        "memory": {"kv_cache": "5GiB"},
        "llamacpp": {"draft_gguf_file": "drafter-Q8_0.gguf"},
        "accept_extra_args": true,
        "extra_args": ["--spec-type", "draft-dflash2"],
    });
    let parsed_hf = parse_strict_value(ConfigKind::Deployment, hf_draft).unwrap();
    let effective_hf =
        resolve_effective_with_checkpoint(&parsed_hf, &host, measured(4 * GIB)).unwrap();
    assert!(effective_hf
        .model
        .draft
        .as_ref()
        .and_then(|d| d.resolved_path.as_deref())
        .is_some_and(|p| p.starts_with("/srv/models/sources/huggingface/")));
    assert_eq!(
        llamacpp(&effective_hf).draft_gguf_file.as_deref(),
        Some("drafter-Q8_0.gguf")
    );

    // 3. `draft_gguf_file` without `model.draft` is rejected.
    let mut orphan = base_deployment.clone();
    orphan["engine_config"] = json!({
        "context_length": 8192,
        "llamacpp": {"draft_gguf_file": "drafter.gguf"},
    });
    let err = resolve_effective_with_checkpoint(&orphan, &host, measured(4 * GIB)).unwrap_err();
    assert_eq!(err.path, "engine_config.llamacpp.draft_gguf_file");

    // 4. Invalid `draft_gguf_file` paths are rejected.
    for bad in [
        "",
        "/abs/draft.gguf",
        "../draft.gguf",
        "sub/../draft.gguf",
        "draft.bin",
    ] {
        let mut invalid_draft = local_draft.clone();
        invalid_draft["engine_config"]["llamacpp"]["draft_gguf_file"] = json!(bad);
        let err = resolve_effective_with_checkpoint(&invalid_draft, &host, measured(4 * GIB))
            .unwrap_err();
        assert_eq!(err.path, "engine_config.llamacpp.draft_gguf_file", "{bad}");
    }

    // 5. Conflicting `--model-draft`, `--spec-draft-model`, and `-md` in
    // extra_args or host-fixed args are rejected when `model.draft` is set.
    let mut approved_host = host.clone();
    approved_host["runtime_profiles"]["local"]["security"]["approved_options"] =
        json!(["--model-draft", "--spec-draft-model"]);
    approved_host["runtime_profiles"]["local"]["security"]["approved_paths"] =
        json!(["/srv/drafts"]);
    for conflicting in [
        json!(["--model-draft", "/srv/drafts/d.gguf"]),
        json!(["--spec-draft-model", "/srv/drafts/d.gguf"]),
        json!(["--model_draft", "/srv/drafts/d.gguf"]),
        json!(["--spec_draft_model", "/srv/drafts/d.gguf"]),
        json!(["-md", "/srv/drafts/d.gguf"]),
    ] {
        let mut conflict = local_draft.clone();
        conflict["engine_config"]["extra_args"] = conflicting.clone();
        let err = resolve_effective_with_checkpoint(&conflict, &approved_host, measured(4 * GIB))
            .unwrap_err();
        assert!(
            err.path == "model.draft" || err.path == "engine_config.extra_args",
            "{conflicting}: {err}"
        );

        let mut host_fixed = approved_host.clone();
        host_fixed["runtime_profiles"]["local"]["args"] = conflicting.clone();
        let err = resolve_effective_with_checkpoint(&local_draft, &host_fixed, measured(4 * GIB))
            .unwrap_err();
        assert!(
            err.path == "model.draft" || err.path == "runtime_profiles.args",
            "host-fixed {conflicting}: {err}"
        );
    }
    assert!(keystone_config::engine_policy::declared_draft_admitted(
        Engine::Llamacpp,
        &["-md".into(), "/srv/drafts/d.gguf".into()],
    )
    .is_err());

    // 6. `speculation: off` still rejects `model.draft`.
    let mut spec_off = base_deployment.clone();
    spec_off["speculation"] = json!("off");
    spec_off["model"]["draft"] = json!({"type": "local", "path": "draft-dir"});
    let err = resolve_effective_with_checkpoint(&spec_off, &host, measured(4 * GIB)).unwrap_err();
    assert!(err.to_string().contains("speculation"), "{err}");

    // 7. Legacy command fingerprint matches the exact pre-PR `origin/main`
    // digest when `draft_gguf_file` is omitted (or explicitly null) and
    // changes when `draft_gguf_file` is declared.
    const LEGACY_PRE_PR_FINGERPRINT: &str =
        "bc57c0a0c93f6ed296a4b5012eaa736461c42e766cbaf5d28b77315015c88ec9";
    let mut legacy = base_deployment.clone();
    legacy.as_object_mut().unwrap().remove("resources");
    legacy["engine_config"] = json!({
        "context_length": 8192,
        "llamacpp": {"gguf_file": "model.gguf"},
    });
    let fp_omitted =
        keystone_config::effective::deployment_command_fingerprint(&legacy, 300_000).unwrap();
    assert_eq!(fp_omitted, LEGACY_PRE_PR_FINGERPRINT);
    let mut explicit_null = legacy.clone();
    explicit_null["engine_config"]["llamacpp"]["draft_gguf_file"] = Value::Null;
    assert_eq!(
        keystone_config::effective::deployment_command_fingerprint(&explicit_null, 300_000)
            .unwrap(),
        LEGACY_PRE_PR_FINGERPRINT
    );
    let mut with_draft_file = local_draft.clone();
    with_draft_file["engine_config"]["llamacpp"]
        .as_object_mut()
        .unwrap()
        .remove("draft_gguf_file");
    let fp_no_file =
        keystone_config::effective::deployment_command_fingerprint(&with_draft_file, 300_000)
            .unwrap();
    let fp_with_file =
        keystone_config::effective::deployment_command_fingerprint(&local_draft, 300_000).unwrap();
    assert_ne!(fp_no_file, fp_with_file);
}

#[test]
fn llamacpp_accepts_ple_file_and_moe_cache_budget_rules() {
    let (base_deployment, host) = fixture();

    // 1. `.gguf` and `.gguf_file` relative paths inside the checkpoint are accepted.
    for ple in [
        "DeepSeek-V4.1-Flash-1214-Engram-IQ4_NL.gguf",
        "engram/DeepSeek-V4.1-Flash-1214-engram-IQ4_NL.gguf_file",
    ] {
        let mut dep = base_deployment.clone();
        dep["engine_config"] = json!({
            "context_length": 8192,
            "llamacpp": {
                "gguf_file": "model-00001-of-00009.gguf",
                "ple_file": ple,
            }
        });
        let parsed =
            keystone_config::parse_strict_value(keystone_config::ConfigKind::Deployment, dep)
                .unwrap();
        let effective =
            resolve_effective_with_checkpoint(&parsed, &host, measured(4 * GIB)).unwrap();
        assert_eq!(llamacpp(&effective).ple_file.as_deref(), Some(ple));
    }

    // 2. Escaping, absolute, empty, or wrong-extension `ple_file` values are rejected.
    for bad in [
        "",
        "/abs/engram.gguf",
        "../engram.gguf",
        "engram/../x.gguf",
        "engram.bin",
    ] {
        let mut dep = base_deployment.clone();
        dep["engine_config"] = json!({
            "context_length": 8192,
            "llamacpp": {"ple_file": bad}
        });
        let err = resolve_effective_with_checkpoint(&dep, &host, measured(4 * GIB)).unwrap_err();
        assert_eq!(err.path, "engine_config.llamacpp.ple_file", "{bad}");
    }

    // 3. Raw `--ple` and `--shard` in extra_args are still refused and point to `llamacpp.ple_file`.
    for flag in ["--ple", "--shard"] {
        let mut dep = base_deployment.clone();
        dep["engine_config"] = json!({
            "context_length": 8192,
            "accept_extra_args": true,
            "extra_args": [flag, "/tmp/engram.gguf"]
        });
        let err = resolve_effective_with_checkpoint(&dep, &host, measured(4 * GIB)).unwrap_err();
        assert!(
            err.to_string().contains("llamacpp.ple_file"),
            "{flag}: {err}"
        );
    }

    // 4. Legacy command fingerprint is unchanged when `ple_file` is omitted or null,
    //    and changes when `ple_file` is declared.
    const LEGACY_PRE_PR_FINGERPRINT: &str =
        "bc57c0a0c93f6ed296a4b5012eaa736461c42e766cbaf5d28b77315015c88ec9";
    let mut legacy = base_deployment.clone();
    legacy.as_object_mut().unwrap().remove("resources");
    legacy["engine_config"] = json!({
        "context_length": 8192,
        "llamacpp": {"gguf_file": "model.gguf"},
    });
    assert_eq!(
        keystone_config::effective::deployment_command_fingerprint(&legacy, 300_000).unwrap(),
        LEGACY_PRE_PR_FINGERPRINT
    );
    let mut with_null = legacy.clone();
    with_null["engine_config"]["llamacpp"]["ple_file"] = Value::Null;
    assert_eq!(
        keystone_config::effective::deployment_command_fingerprint(&with_null, 300_000).unwrap(),
        LEGACY_PRE_PR_FINGERPRINT
    );
    let mut with_ple = legacy.clone();
    with_ple["engine_config"]["llamacpp"]["ple_file"] = json!("engram.gguf");
    assert_ne!(
        keystone_config::effective::deployment_command_fingerprint(&with_ple, 300_000).unwrap(),
        LEGACY_PRE_PR_FINGERPRINT
    );

    // 5. `moe_cache_budget_bytes` activates only for `--cpu-moe` + `--moe-cache-mib` + `--no-host`
    //    and never with `--load-mode dio`.
    let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        keystone_config::llamacpp::moe_cache_budget_bytes(&args(&[
            "--cpu-moe",
            "--moe-cache-mib",
            "44000",
            "--no-host",
            "--load-mode",
            "mmap",
        ])),
        Some(44_000 * 1024 * 1024)
    );
    // Missing `--no-host` must not reduce resident weights.
    assert_eq!(
        keystone_config::llamacpp::moe_cache_budget_bytes(&args(&[
            "--cpu-moe",
            "--moe-cache-mib",
            "44000",
            "--load-mode",
            "mmap",
        ])),
        None
    );
    // `--load-mode dio` pins full host experts and must not reduce resident weights.
    assert_eq!(
        keystone_config::llamacpp::moe_cache_budget_bytes(&args(&[
            "--cpu-moe",
            "--moe-cache-mib",
            "44000",
            "--no-host",
            "--load-mode",
            "dio",
        ])),
        None
    );
}
