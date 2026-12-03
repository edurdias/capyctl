//! ADR 0018 §2, amendment A4: state-local engines registration.
//! The role's own document is never rewritten.
//! CPU tests only; they are not qualification.
use capyctl_config::registration::*;
use capyctl_config::remote_roles::HostConfig;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn host_doc(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("host.yaml");
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::write(
        &path,
        format!(
            "# operator notes\n{}",
            HostConfig::template(&dir.join("state"))
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn profile() -> serde_json::Value {
    serde_json::json!({"engine":"vllm","revision":1,"executable":"/opt/v/bin/vllm",
        "build_fingerprint":"0.29.0","args":[],"env":{},
        "log_policy":{"max_file_bytes":"16MiB","retained_files":3},
        "security":{"deep_park":"enabled","trust_remote_code":false,
            "credential_ref":"secret://engine-key","admin_credential_ref":"secret://admin-key"}})
}

fn host_value(path: &Path) -> serde_json::Value {
    capyctl_config::parse_strict(
        capyctl_config::ConfigKind::Host,
        &std::fs::read_to_string(path).unwrap(),
    )
    .unwrap()
}

// T04, ADR 0018 amendment A4 / SPEC §15.1: one state-local resolver.
#[test]
fn the_engines_file_lives_in_the_role_state_directory() {
    assert_eq!(
        engines_path(Path::new("/var/lib/capyctl/host")),
        Path::new("/var/lib/capyctl/host/engines.yaml")
    );
    assert_eq!(
        legacy_engines_path(Some(Path::new("/etc/capyctl/x.yaml")), None).unwrap(),
        Path::new("/etc/capyctl/engines.yaml")
    );
    assert_eq!(
        legacy_engines_path(None, Some(Path::new("/home/u/.config"))).unwrap(),
        Path::new("/home/u/.config/capyctl/engines.yaml")
    );
    let env = |k: &str| (k == "HOME").then(|| "/home/u".to_string());
    assert_eq!(config_home(&env).unwrap(), Path::new("/home/u/.config"));
    let xdg = |k: &str| (k == "XDG_CONFIG_HOME").then(|| "/x".to_string());
    assert_eq!(config_home(&xdg).unwrap(), Path::new("/x"));
}

// SPEC §15.2 / T03 T04: registration creates every missing parent privately,
// but retains the permissions of directories that an installation already has.
#[test]
fn registration_creation_is_private_under_a_permissive_umask() {
    const CHILD: &str = "CAPYCTL_TEST_REGISTRATION_UMASK";
    if std::env::var_os(CHILD).is_none() {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "registration_creation_is_private_under_a_permissive_umask",
            ])
            .env(CHILD, "1");
        // The umask changes only in the child, immediately before exec.
        unsafe {
            command.pre_exec(|| {
                libc::umask(0);
                Ok(())
            });
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("\nrunning 1 test\n") && stdout.contains("test result: ok. 1 passed;"),
            "{stdout}"
        );
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let existing = root.path().join("existing");
    std::fs::create_dir(&existing).unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o775)).unwrap();
    let state = existing.join("new/state");
    let path = state.join("engines.yaml");
    let lock = lock_engines(&path).unwrap();
    write_engines(&EnginesFile::load(&path).unwrap(), &lock, None).unwrap();
    for directory in [existing.join("new"), state] {
        assert_eq!(
            std::fs::metadata(directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    for file in [path, existing.join("new/state/engines.yaml.lock")] {
        assert_eq!(
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(
        std::fs::metadata(existing).unwrap().permissions().mode() & 0o777,
        0o775
    );
}

// T04 T03: the first write creates the file at revision 1 with mode 0600;
// the host document is never touched; the merged host document parses.
#[test]
fn a_write_creates_the_engines_file_and_never_touches_the_host_document() {
    let dir = tempfile::tempdir().unwrap();
    let host = host_doc(dir.path());
    let before = std::fs::read(&host).unwrap();
    let path = capyctl_config::test_support::host_engines_path(&host);
    let mut engines = EnginesFile::load(&path).unwrap();
    assert_eq!((engines.revision, engines.profiles.len()), (0, 0));
    engines.profiles.insert("vllm".into(), profile());
    let lock = lock_engines(&path).unwrap();
    assert_eq!(
        write_engines(&engines, &lock, Some(&host_value(&host))).unwrap(),
        1
    );
    drop(lock);
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(
        written.starts_with("# capyctl-document-revision: 1\n"),
        "{written}"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::read(&host).unwrap(),
        before,
        "host.yaml is never rewritten"
    );
    let config = HostConfig::load(&host).unwrap();
    assert!(config.profiles.contains_key("vllm"));
    assert_eq!(config.document["runtime_profiles"]["vllm"], profile());
    let lock = lock_engines(&path).unwrap();
    assert_eq!(
        write_engines(&EnginesFile::load(&path).unwrap(), &lock, None).unwrap(),
        2
    );
}

// T03 (owner decision 2026-09-25): the same profile name in the host document
// and the engines file is refused, at load and at write.
#[test]
fn a_name_in_both_files_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let host = host_doc(dir.path());
    let mut document = host_value(&host);
    document["runtime_profiles"]["vllm"] = profile();
    std::fs::write(&host, document.to_string()).unwrap();
    let path = capyctl_config::test_support::host_engines_path(&host);
    let mut engines = EnginesFile::load(&path).unwrap();
    engines.profiles.insert("vllm".into(), profile());
    let lock = lock_engines(&path).unwrap();
    let refused = write_engines(&engines, &lock, Some(&document)).unwrap_err();
    assert!(
        refused.detail.contains("vllm") && refused.detail.contains("both"),
        "{refused:?}"
    );
    assert!(!path.exists(), "nothing was written");
    std::fs::write(
        &path,
        format!(
            "kind: engines\nschema_version: 1\nruntime_profiles:\n  vllm: {}\n",
            profile()
        ),
    )
    .unwrap();
    let error = HostConfig::load(&host).unwrap_err();
    assert_eq!(error.path, "runtime_profiles.vllm");
}

// T04: the lock serializes writers, so no update is lost.
#[test]
fn concurrent_writers_never_lose_an_update() {
    let dir = tempfile::tempdir().unwrap();
    let host = host_doc(dir.path());
    let path = capyctl_config::test_support::host_engines_path(&host);
    let workers: Vec<_> = ["a", "b", "c", "d"]
        .into_iter()
        .map(|name| {
            let (path, host) = (path.clone(), host_value(&host));
            std::thread::spawn(move || {
                let lock = lock_engines(&path).unwrap();
                let mut engines = EnginesFile::load(&path).unwrap();
                engines.profiles.insert(name.into(), profile());
                write_engines(&engines, &lock, Some(&host)).unwrap()
            })
        })
        .collect();
    let mut revisions: Vec<u64> = workers.into_iter().map(|w| w.join().unwrap()).collect();
    revisions.sort();
    assert_eq!(revisions, vec![1, 2, 3, 4]);
    assert_eq!(EnginesFile::load(&path).unwrap().profiles.len(), 4);
}

// T03 (Review Focus 4): an engines file whose merged host document would
// exceed the publication bound is refused before anything is written.
#[test]
fn a_document_over_the_publication_bound_is_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let host = host_doc(dir.path());
    let path = capyctl_config::test_support::host_engines_path(&host);
    let mut engines = EnginesFile::load(&path).unwrap();
    for i in 0..80 {
        let mut p = profile();
        p["args"] = serde_json::json!(["--served-model-name", "x".repeat(300)]);
        engines.profiles.insert(format!("p{i}"), p);
    }
    let lock = lock_engines(&path).unwrap();
    let error = write_engines(&engines, &lock, Some(&host_value(&host))).unwrap_err();
    assert!(error.detail.contains("32768"), "{error:?}");
    assert!(!path.exists());
}

// T03: an engines file is strict: unknown fields and another kind are refused.
#[test]
fn the_engines_file_is_strict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engines.yaml");
    for text in [
        "kind: host\nschema_version: 1\nname: x\n",
        "kind: engines\nschema_version: 1\nruntime_profiles: {}\nextra: 1\n",
    ] {
        assert!(EnginesFile::parse(&path, text).is_err(), "{text}");
    }
    let ok = EnginesFile::parse(
        &path,
        "# capyctl-document-revision: 7\nkind: engines\nschema_version: 1\nruntime_profiles: {}\n",
    )
    .unwrap();
    assert_eq!(ok.revision, 7);
}

use capyctl_config::effective::InstallationDrift;
use capyctl_config::engine_policy::Engine;

fn spec(engine: Engine) -> ProfileSpec {
    ProfileSpec {
        engine,
        executable: match engine {
            Engine::Vllm => "/home/u/venv/bin/vllm".into(),
            Engine::Sglang => "/home/u/venv/bin/python3".into(),
            Engine::Tensorfold => "/home/u/venv/bin/tensorfold".into(),
            Engine::Llamacpp => "/home/u/llama.cpp/build/bin/llama-server".into(),
            Engine::TensorrtLlm => "/home/u/tensorrt-llm-1.2.1-venv/bin/trtllm-serve".into(),
            Engine::Custom => "/home/u/basal-venv/bin/basal-serve".into(),
        },
        build_fingerprint: "0.29.0".into(),
        deep_park: true,
        installation_drift: InstallationDrift::Warn,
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

// T14 T21: a built profile carries both per-launch key references, deep
// park as asked, drift only when refused, and passes the resolution rules.
#[test]
fn a_built_profile_passes_the_resolution_rules() {
    for engine in [Engine::Vllm, Engine::Sglang] {
        let profile = profile_document(&spec(engine));
        assert_eq!(profile["revision"], 1);
        assert_eq!(profile["security"]["credential_ref"], "secret://engine-key");
        assert_eq!(
            profile["security"]["admin_credential_ref"],
            "secret://admin-key"
        );
        assert_eq!(profile["security"]["deep_park"], "enabled");
        assert!(profile["security"].get("installation_drift").is_none());
        check_profile("vllm", &profile).unwrap();
    }
    let mut refusing = spec(Engine::Vllm);
    refusing.installation_drift = InstallationDrift::Refuse;
    refusing.deep_park = false;
    let profile = profile_document(&refusing);
    assert_eq!(profile["security"]["installation_drift"], "refuse");
    assert_eq!(profile["security"]["deep_park"], "disabled");
}

// T14: reserved arguments stay reserved; SGLang takes no host-fixed args.
#[test]
fn profile_arguments_follow_the_existing_rules() {
    let mut vllm = spec(Engine::Vllm);
    vllm.args = vec!["--port".into(), "1".into()];
    assert!(check_profile("vllm", &profile_document(&vllm)).is_err());
    vllm.args = vec!["--max-num-seqs".into(), "8".into()];
    check_profile("vllm", &profile_document(&vllm)).unwrap();
    let mut sglang = spec(Engine::Sglang);
    sglang.args = vec!["--mem-fraction-static".into(), "0.5".into()];
    assert!(check_profile("sglang", &profile_document(&sglang)).is_err());
}

// T01 T03: names are short lowercase identifiers.
#[test]
fn profile_names_are_bounded_identifiers() {
    for good in ["vllm", "sglang", "vllm-patched", "v2_exl3"] {
        assert!(valid_profile_name(good), "{good}");
    }
    for bad in ["", "Vllm", "-x", "a.b", "a/b", &"x".repeat(65)] {
        assert!(!valid_profile_name(bad), "{bad}");
    }
    assert!(check_profile("Bad Name", &profile_document(&spec(Engine::Vllm))).is_err());
}

// T22: the verified set; anything else is `custom`.
#[test]
fn the_verified_set_marks_custom_builds() {
    assert!(is_verified(Engine::Vllm, "0.29.0"));
    assert!(is_verified(Engine::Vllm, "0.30.0"));
    assert!(!is_verified(Engine::Vllm, "0.30.1"));
    assert!(is_verified(Engine::Vllm, "0.31.0"));
    assert!(!is_verified(Engine::Vllm, "0.31.1"));
    assert!(is_verified(Engine::Vllm, "0.32.0"));
    assert!(!is_verified(Engine::Vllm, "0.32.1"));
    assert!(is_verified(Engine::Sglang, "0.5.20"));
    assert!(is_verified(Engine::Sglang, "0.5.21"));
    assert!(is_verified(Engine::Sglang, "0.5.22"));
    assert!(!is_verified(Engine::Sglang, "0.5.23"));
    assert!(!is_verified(Engine::Vllm, "0.33.0"));
    assert!(!is_verified(Engine::Vllm, "0.34.0"));
    assert!(!is_verified(Engine::Sglang, "0.5.20+custom"));
    assert!(!is_verified(Engine::Vllm, "0.5.20"));
}

/// A native TensorFold release's profile as `engine add` builds it.
fn native_spec(version: &str, checksums_verified: bool) -> ProfileSpec {
    use capyctl_config::tensorfold_native::{NativeRegistration, TensorfoldLine};
    ProfileSpec {
        executable: format!("/home/u/tensorfold-{version}/bin/tensorfold-native").into(),
        build_fingerprint: version.into(),
        deep_park: false,
        line: TensorfoldLine::Native,
        native: Some(NativeRegistration {
            families: [("nemotron_h".to_owned(), vec!["mlx-q4g64".to_owned()])].into(),
            checksums_verified,
        }),
        ..spec(Engine::Tensorfold)
    }
}

// T41 T17 (ADR 0039 §1, §2): a native profile is written with `line: native`
// and its `native` record and passes the resolution rules; a 0.6 profile is
// written exactly as before (no `line`, no `native`), and the two coexist in
// one engines.yaml under their own names.
#[test]
fn a_native_profile_states_its_line_and_the_06_one_is_unchanged() {
    let native = profile_document(&native_spec("1.1.5", true));
    assert_eq!(native["line"], "native");
    assert_eq!(native["native"]["checksums_verified"], true);
    assert_eq!(native["native"]["families"]["nemotron_h"][0], "mlx-q4g64");
    assert_eq!(native["security"]["deep_park"], "disabled");
    check_profile("tensorfold-1-1-5", &native).unwrap();
    let mut python_spec = spec(Engine::Tensorfold);
    python_spec.build_fingerprint = "0.6.6".into();
    python_spec.deep_park = false;
    let python = profile_document(&python_spec);
    assert!(python.get("line").is_none(), "{python}");
    assert!(python.get("native").is_none(), "{python}");
    check_profile("tensorfold", &python).unwrap();
    // A Python-line spec carrying a native record writes neither field.
    let stray = profile_document(&ProfileSpec {
        line: Default::default(),
        ..native_spec("1.0.0", false)
    });
    assert!(stray.get("line").is_none() && stray.get("native").is_none());

    let dir = tempfile::tempdir().unwrap();
    let document = host_doc(dir.path());
    let engines = capyctl_config::test_support::host_engines_path(&document);
    let lock = lock_engines(&engines).unwrap();
    let mut file = EnginesFile::load(&engines).unwrap();
    file.profiles.insert("tensorfold".into(), python);
    file.profiles
        .insert("tensorfold-1-1-5".into(), native.clone());
    write_engines(&file, &lock, Some(&host_value(&document))).unwrap();
    let loaded = EnginesFile::load(&engines).unwrap();
    assert_eq!(loaded.profiles["tensorfold-1-1-5"], native);
    let mut host = host_value(&document);
    merge_into_host(&mut host, &loaded).unwrap();
    assert_eq!(
        host["runtime_profiles"]["tensorfold-1-1-5"]["line"],
        "native"
    );
    assert!(host["runtime_profiles"]["tensorfold"].get("line").is_none());
}

// T41 (ADR 0039 §1, §3): the line-aware verified set: the native line reads
// its own certified set, never 0.6's; the file name decides a role's own
// installation's line.
#[test]
fn the_line_decides_which_verified_set_a_tensorfold_version_reads() {
    use capyctl_config::tensorfold_native::TensorfoldLine;
    assert!(is_verified_line(
        Engine::Tensorfold,
        TensorfoldLine::Python,
        "0.6.6"
    ));
    assert!(!is_verified_line(
        Engine::Tensorfold,
        TensorfoldLine::Native,
        "0.6.6"
    ));
    for version in ["1.0.3", "1.2.0"] {
        assert!(!is_verified_line(
            Engine::Tensorfold,
            TensorfoldLine::Native,
            version
        ));
    }
    // ADR 0039 §3: 1.0.0 and 1.1.5 are certified once their rows pass.
    for version in ["1.0.0", "1.1.5"] {
        assert_eq!(
            is_verified_line(Engine::Tensorfold, TensorfoldLine::Native, version),
            capyctl_config::tensorfold_native::is_certified(version)
        );
    }
    assert!(is_verified_line(
        Engine::Vllm,
        TensorfoldLine::Native,
        "0.29.0"
    ));
    assert_eq!(
        executable_line(Engine::Tensorfold, Path::new("/r/bin/tensorfold-native")),
        TensorfoldLine::Native
    );
    assert_eq!(
        executable_line(Engine::Tensorfold, Path::new("/v/bin/tensorfold")),
        TensorfoldLine::Python
    );
    assert_eq!(
        profile_line(&profile_document(&native_spec("1.0.0", true))),
        TensorfoldLine::Native
    );
    assert_eq!(profile_line(&profile()), TensorfoldLine::Python);
}

// ADR 0018 §3: only a change confined to runtime profiles is live.
#[test]
fn profile_only_changes_are_recognised() {
    let dir = tempfile::tempdir().unwrap();
    let old: serde_json::Value =
        serde_json::from_str(&HostConfig::template(&dir.path().join("state"))).unwrap();
    let mut new = old.clone();
    new["runtime_profiles"]["vllm"] = profile_document(&spec(Engine::Vllm));
    assert!(only_profiles_differ(&old, &new));
    assert_eq!(added_profiles(&old, &new), vec!["vllm".to_string()]);
    assert_eq!(removed_profiles(&new, &old), vec!["vllm".to_string()]);
    let mut edited = new.clone();
    edited["load_report_interval"] = "9s".into();
    assert!(!only_profiles_differ(&old, &edited));
}

// T04 T37 (ADR 0018 §2; review decision C1): the CLI is the only writer of
// engines.yaml and may run as root (`sudo capyctl engine …`) under the system
// units. A rewrite keeps the file's owner and mode, so the service user can
// still read it; a new file is created for the owner the CLI names (the
// role's service user), mode 0600, and so is its lock.
#[test]
fn a_rewrite_keeps_the_owner_and_mode_and_a_new_file_takes_the_named_owner() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let host = host_doc(dir.path());
    let path = capyctl_config::test_support::host_engines_path(&host);
    let me = std::fs::metadata(dir.path()).unwrap();
    let owner = Some((me.uid(), me.gid()));
    let lock = lock_engines_for(&path, owner).unwrap();
    let mut engines = EnginesFile::load(&path).unwrap();
    engines.profiles.insert("vllm".into(), profile());
    write_engines(&engines, &lock, None).unwrap();
    drop(lock);
    for file in [path.clone(), path.with_file_name("engines.yaml.lock")] {
        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (me.uid(), me.gid()), "{file:?}");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{file:?}");
    }
    // The operator made it group-readable for the service's group: kept.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let lock = lock_engines(&path).unwrap();
    let mut engines = EnginesFile::load(&path).unwrap();
    engines.profiles.remove("vllm");
    write_engines(&engines, &lock, None).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

// ADR 0018 §2 hardening (2026-09-25): a hard link planted at `engines.yaml.lock`
// before the CLI runs as root must not let its `fchown` reach the file the
// link really points at (they share one inode). `lock_engines_for` refuses
// it instead of chowning the victim.
#[test]
fn lock_refuses_a_hard_linked_lock_file() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("victim.txt");
    std::fs::write(&victim, b"do not touch").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    let before = std::fs::metadata(&victim).unwrap();
    let path = dir.path().join("engines.yaml");
    let lock_path = dir.path().join("engines.yaml.lock");
    std::fs::hard_link(&victim, &lock_path).unwrap();
    let me = std::fs::metadata(dir.path()).unwrap();
    let err = match lock_engines_for(&path, Some((me.uid(), me.gid()))) {
        Ok(_) => panic!("expected the hard-linked lock file to be refused"),
        Err(e) => e,
    };
    assert!(err.detail.contains("one link"), "{}", err.detail);
    let after = std::fs::metadata(&victim).unwrap();
    assert_eq!((before.uid(), before.gid()), (after.uid(), after.gid()));
    assert_eq!(
        before.permissions().mode() & 0o777,
        after.permissions().mode() & 0o777
    );
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "do not touch");
}

// As above, for `engines.yaml` itself: a hard link there must not have its
// owner/mode copied onto the freshly written file, nor its inode touched.
#[test]
fn write_refuses_a_hard_linked_engines_file() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("victim.txt");
    let seed = EnginesFile {
        path: victim.clone(),
        revision: 0,
        profiles: Default::default(),
    };
    std::fs::write(&victim, seed.render(0)).unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    let before = std::fs::metadata(&victim).unwrap();
    let before_text = std::fs::read_to_string(&victim).unwrap();
    let path = dir.path().join("engines.yaml");
    std::fs::hard_link(&victim, &path).unwrap();
    let lock = lock_engines(&path).unwrap();
    let mut engines = EnginesFile::load(&path).unwrap();
    engines.profiles.insert("vllm".into(), profile());
    let err = write_engines(&engines, &lock, None).unwrap_err();
    assert!(err.detail.contains("one link"), "{}", err.detail);
    let after = std::fs::metadata(&victim).unwrap();
    assert_eq!((before.uid(), before.gid()), (after.uid(), after.gid()));
    assert_eq!(
        before.permissions().mode() & 0o777,
        after.permissions().mode() & 0o777
    );
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), before_text);
}

/// SPEC §13.3 amendment (owner decision 2026-09-25): `engine add` records the
/// CUDA toolkit: `CUDA_HOME` when it holds `bin/nvcc`, else `/usr/local/cuda`
/// when it does, else nothing; the profile it writes passes the resolution
/// rules and names `cuda_home` only when detected.
// T03 T21
#[test]
fn engine_add_detects_and_writes_the_cuda_home() {
    use capyctl_config::registration::{check_profile, detect_cuda_home, profile_document};
    use std::path::{Path, PathBuf};
    let nvcc_in = |homes: &'static [&'static str]| {
        move |nvcc: &Path| {
            homes
                .iter()
                .any(|home| nvcc == Path::new(home).join("bin/nvcc"))
        }
    };
    assert_eq!(
        detect_cuda_home(
            Some("/opt/cuda-13.0/"),
            nvcc_in(&["/opt/cuda-13.0", "/usr/local/cuda"])
        ),
        Some(PathBuf::from("/opt/cuda-13.0"))
    );
    // A CUDA_HOME without nvcc, or not absolute, falls back to /usr/local/cuda.
    for env in [Some("/opt/empty"), Some("cuda"), Some("/opt/../cuda"), None] {
        assert_eq!(
            detect_cuda_home(env, nvcc_in(&["/usr/local/cuda", "/opt/../cuda"])),
            Some(PathBuf::from("/usr/local/cuda")),
            "{env:?}"
        );
    }
    assert_eq!(detect_cuda_home(None, nvcc_in(&[])), None);

    let mut with = spec(Engine::Vllm);
    with.cuda_home = Some(PathBuf::from("/usr/local/cuda"));
    let document = profile_document(&with);
    assert_eq!(document["cuda_home"], "/usr/local/cuda");
    check_profile("vllm", &document).expect("a detected cuda_home is valid");
    assert!(profile_document(&spec(Engine::Vllm))
        .get("cuda_home")
        .is_none());
}

// T37 (ADR 0014 §8): approvals `engine add` records are written only when
// named, pass the resolution rules, and survive into the host document a host
// role loads and publishes (engines.yaml merged unchanged).
#[test]
fn approvals_are_written_and_reach_the_host_document() {
    let profile = profile_document(&spec(Engine::Tensorfold));
    assert!(profile["security"].get("approved_options").is_none());
    assert!(profile["security"].get("approved_paths").is_none());

    let mut approving = spec(Engine::Tensorfold);
    approving.deep_park = false;
    approving.build_fingerprint = "0.6.0".into();
    approving.approved_options = vec!["--drafter".into()];
    approving.approved_paths = vec!["/srv/drafters".into()];
    let profile = profile_document(&approving);
    assert_eq!(
        profile["security"]["approved_options"],
        serde_json::json!(["--drafter"])
    );
    assert_eq!(
        profile["security"]["approved_paths"],
        serde_json::json!(["/srv/drafters"])
    );
    check_profile("tf-drafter", &profile).unwrap();
    let mut relative = approving.clone();
    relative.approved_paths = vec!["drafters".into()];
    assert!(check_profile("tf-drafter", &profile_document(&relative)).is_err());
    let mut bare = approving.clone();
    bare.approved_options = vec!["drafter".into()];
    assert!(check_profile("tf-drafter", &profile_document(&bare)).is_err());

    let dir = tempfile::tempdir().unwrap();
    let host = host_doc(dir.path());
    let path = capyctl_config::test_support::host_engines_path(&host);
    let mut engines = EnginesFile::load(&path).unwrap();
    engines
        .profiles
        .insert("tf-drafter".into(), profile.clone());
    let lock = lock_engines(&path).unwrap();
    write_engines(&engines, &lock, Some(&host_value(&host))).unwrap();
    drop(lock);
    let config = HostConfig::load(&host).unwrap();
    assert_eq!(config.document["runtime_profiles"]["tf-drafter"], profile);
    let security = &config.document["runtime_profiles"]["tf-drafter"]["security"];
    assert_eq!(
        security["approved_options"],
        serde_json::json!(["--drafter"])
    );
    assert_eq!(
        security["approved_paths"],
        serde_json::json!(["/srv/drafters"])
    );
}

/// A profile a newer release wrote for an engine kind this release does not
/// know (for example `tensorfold` read by 0.1.0, or `llamacpp` read by a
/// release before ADR 0029).
fn future_profile() -> serde_json::Value {
    let mut future = profile();
    future["engine"] = "futureengine".into();
    future
}

// T03 T04 (ADR 0018 §2 amendment A3): engines.yaml shared with a newer release
// may hold a profile for an engine kind this release does not know. That
// profile is skipped, with its name and kind reported, and the rest loads;
// the file itself keeps it. T42 (ADR 0029 §2): a release before llama.cpp
// reads a `llamacpp` profile as this one reads `futureengine`; this release
// knows the kind and loads it.
#[test]
fn a_profile_for_an_unknown_engine_kind_is_skipped_and_kept_in_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let host = host_doc(dir.path());
    let path = capyctl_config::test_support::host_engines_path(&host);
    let mut engines = EnginesFile::load(&path).unwrap();
    engines.profiles.insert("vllm".into(), profile());
    engines.profiles.insert("future".into(), future_profile());
    let llamacpp = profile_document(&ProfileSpec {
        build_fingerprint: "0.6.0+d812350".into(),
        deep_park: false,
        ..spec(Engine::Llamacpp)
    });
    engines.profiles.insert("llamacpp".into(), llamacpp);
    let lock = lock_engines(&path).unwrap();
    write_engines(&engines, &lock, Some(&host_value(&host))).unwrap();
    drop(lock);

    let loaded = EnginesFile::load(&path).unwrap();
    assert!(loaded.profiles.contains_key("future"), "the file keeps it");
    let (runnable, skipped) = loaded.runnable();
    assert_eq!(
        runnable.keys().collect::<Vec<_>>(),
        vec!["llamacpp", "vllm"]
    );
    assert_eq!(
        skipped,
        vec![UnknownEngineProfile {
            profile: "future".into(),
            engine: "futureengine".into()
        }]
    );
    let warning = skipped[0].warning(&path);
    assert!(
        warning.contains("future") && warning.contains("futureengine"),
        "{warning}"
    );

    let config = HostConfig::load(&host).expect("the host starts");
    assert!(config.profiles.contains_key("vllm"));
    assert!(config.profiles.contains_key("llamacpp"));
    assert!(!config.profiles.contains_key("future"));
    assert!(config.publication_document()["runtime_profiles"]
        .get("future")
        .is_none());
}

// T49 T03 T04 (SPEC R01/T49, ADR 0038 amendment): keeping an old TensorRT-LLM profile
// never prevents another registration, and neither source document is rewritten.
#[test]
fn adding_an_engine_keeps_held_out_profiles_but_does_not_run_them() {
    let dir = tempfile::tempdir().unwrap();
    let host = host_doc(dir.path());
    let original = std::fs::read(&host).unwrap();
    let path = capyctl_config::test_support::host_engines_path(&host);
    let mut held_out = profile();
    held_out["engine"] = "tensorrt-llm".into();
    held_out["security"]["deep_park"] = "disabled".into();
    let mut engines = EnginesFile::load(&path).unwrap();
    engines.profiles.insert("old-trt".into(), held_out.clone());
    let lock = lock_engines(&path).unwrap();
    write_engines(&engines, &lock, Some(&host_value(&host))).unwrap();
    drop(lock);

    let lock = lock_engines(&path).unwrap();
    let mut engines = EnginesFile::load(&path).unwrap();
    engines.profiles.insert("vllm".into(), profile());
    assert_eq!(
        write_engines(&engines, &lock, Some(&host_value(&host))).unwrap(),
        2
    );
    drop(lock);

    let saved = EnginesFile::load(&path).unwrap();
    assert_eq!(saved.profiles["old-trt"], held_out);
    let (runnable, skipped) = saved.runnable();
    assert_eq!(runnable.len(), 1);
    assert!(runnable.contains_key("vllm"));
    assert_eq!(
        skipped,
        vec![UnknownEngineProfile {
            profile: "old-trt".into(),
            engine: "tensorrt-llm".into(),
        }]
    );
    let warning = skipped[0].warning(&path);
    assert!(
        warning.contains("capyctl engine remove old-trt"),
        "{warning}"
    );
    let loaded = HostConfig::load(&host).unwrap();
    assert_eq!(loaded.profiles, runnable);
    assert!(loaded.document["runtime_profiles"].get("old-trt").is_none());
    // T49: the authenticated source retains the historical profile so an
    // upgraded server can report the release refusal, not profile-not-found.
    assert_eq!(
        loaded.publication_document()["runtime_profiles"]["old-trt"],
        held_out
    );
    assert_eq!(loaded.held_out_profiles.len(), 1);
    assert_eq!(std::fs::read(&host).unwrap(), original);
}

// T49 T03: a held-out profile written directly in host.yaml follows the
// same runtime filtering rule and warning as one in engines.yaml.
#[test]
fn loading_a_host_skips_direct_held_out_profiles_without_rewriting_it() {
    let dir = tempfile::tempdir().unwrap();
    let host = host_doc(dir.path());
    let mut document = host_value(&host);
    let mut held_out = profile();
    held_out["engine"] = "tensorrt-llm".into();
    held_out["security"]["deep_park"] = "disabled".into();
    document["runtime_profiles"]["old-trt"] = held_out;
    document["runtime_profiles"]["vllm"] = profile();
    std::fs::write(&host, document.to_string()).unwrap();
    let original = std::fs::read(&host).unwrap();

    let loaded = HostConfig::load(&host).unwrap();
    assert_eq!(loaded.profiles.len(), 1);
    assert!(loaded.profiles.contains_key("vllm"));
    assert!(loaded.document["runtime_profiles"].get("old-trt").is_none());
    // T49: runtime and source publication intentionally differ.
    assert_eq!(
        loaded.publication_document()["runtime_profiles"]["old-trt"],
        document["runtime_profiles"]["old-trt"]
    );
    assert_eq!(loaded.skipped_profiles.len(), 1);
    let warning = loaded.skipped_profiles[0].warning(&host);
    assert!(
        warning.contains("capyctl engine remove old-trt"),
        "{warning}"
    );
    assert_eq!(std::fs::read(&host).unwrap(), original);

    let none = capyctl_config::engine_settings::EngineOverrides::default();
    let configured = loaded
        .with_engines(&none, &none, &|_, _| {
            panic!("no local executable is configured")
        })
        .unwrap();
    assert_eq!(configured.skipped_profiles.len(), 1);
    assert_eq!(
        configured.publication_document()["runtime_profiles"]["old-trt"],
        document["runtime_profiles"]["old-trt"]
    );
    assert!(!configured.profiles.contains_key("old-trt"));
    assert!(configured.document["runtime_profiles"]
        .get("old-trt")
        .is_none());
}

// T49 T03: filtering runtime documents must not hide malformed known
// profiles or manufacture a runtime_profiles field in a document without one.
#[test]
fn runtime_filtering_only_removes_unavailable_engine_profiles() {
    for profiles in [
        serde_json::json!({}),
        serde_json::json!({"runtime_profiles": null}),
        serde_json::json!({"runtime_profiles": []}),
        serde_json::json!({"runtime_profiles": {
            "missing": {},
            "non-string": {"engine": 5},
            "malformed-vllm": {"engine": "vllm", "executable": 5},
        }}),
    ] {
        let mut document = profiles.clone();
        assert!(filter_runtime_profiles(&mut document).is_empty());
        assert_eq!(document, profiles);
    }
    let mut document = serde_json::json!({"runtime_profiles": {
        "future": future_profile(),
        "held-out": {"engine": "tensorrt-llm"},
        "vllm": profile(),
    }});
    let skipped = filter_runtime_profiles(&mut document);
    assert_eq!(
        skipped,
        vec![
            UnknownEngineProfile {
                profile: "future".into(),
                engine: "futureengine".into(),
            },
            UnknownEngineProfile {
                profile: "held-out".into(),
                engine: "tensorrt-llm".into(),
            },
        ]
    );
    assert_eq!(
        document,
        serde_json::json!({"runtime_profiles": {"vllm": profile()}})
    );
}

// SPEC §15.3, R01/T49: unknown and held-out kinds are skipped. Other
// known kinds remain strictly validated, and a missing or non-string
// `engine` is still refused.
#[test]
fn a_known_engine_kind_is_still_validated_strictly() {
    for broken in [
        {
            let mut p = profile();
            p["executable"] = 5.into();
            p
        },
        {
            let mut p = profile();
            p["engine"] = 5.into();
            p
        },
        {
            let mut p = profile();
            p.as_object_mut().unwrap().remove("engine");
            p
        },
    ] {
        let dir = tempfile::tempdir().unwrap();
        let host = host_doc(dir.path());
        std::fs::write(
            capyctl_config::test_support::host_engines_path(&host),
            format!(
                "kind: engines\nschema_version: 1\nruntime_profiles:\n  broken: {broken}\n  future: {}\n",
                future_profile()
            ),
        )
        .unwrap();
        let loaded =
            EnginesFile::load(&capyctl_config::test_support::host_engines_path(&host)).unwrap();
        let (runnable, skipped) = loaded.runnable();
        assert_eq!(skipped.len(), 1, "only `future` is skipped");
        assert!(
            check_profile("broken", &runnable["broken"]).is_err(),
            "a broken profile is still refused: {broken}"
        );
    }
}

// T14: engine add --env/--approve-env are saved in the profile and checked like YAML.
#[test]
fn profile_document_saves_env_and_approvals() {
    let mut spec = spec(Engine::Vllm);
    spec.env = std::collections::BTreeMap::from([(
        "TORCH_NCCL_ASYNC_ERROR_HANDLING".to_owned(),
        "1".to_owned(),
    )]);
    spec.approved_env = vec!["MBX_*".into()];
    let doc = profile_document(&spec);
    assert_eq!(doc["env"]["TORCH_NCCL_ASYNC_ERROR_HANDLING"], "1");
    assert_eq!(
        doc["security"]["approved_env"],
        serde_json::json!(["MBX_*"])
    );
    check_profile("p", &doc).unwrap();
    spec.env.insert("NCCL_DEBUG".into(), "INFO".into());
    let refused = check_profile("p", &profile_document(&spec)).unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("engine_env_reserved:NCCL_DEBUG"),
        "{refused}"
    );
}

// T39: a profile added without the flags is written exactly as before.
#[test]
fn profile_without_flags_is_unchanged() {
    let fixture = spec(Engine::Vllm);
    // Frozen copy of the document written before the env fields existed.
    let before = serde_json::json!({
        "engine": "vllm",
        "revision": 1,
        "executable": fixture.executable.to_string_lossy(),
        "build_fingerprint": "0.29.0",
        "args": [],
        "env": {},
        "log_policy": {"max_file_bytes": "16MiB", "retained_files": 3},
        "security": {
            "deep_park": "enabled",
            "trust_remote_code": false,
            "credential_ref": "secret://engine-key",
            "admin_credential_ref": "secret://admin-key",
        },
    });
    assert_eq!(profile_document(&fixture), before);
}

// T49 T14 (ADR 0038 §2): a TensorRT-LLM version is verified only beside the
// torch build its entry names; a qualified version beside another torch
// build, or with none recorded, lists `custom`. The shipped set has no
// TensorRT-LLM entry until TR1–TR11 (and the pre-releases' rows) pass.
#[test]
fn a_tensorrt_llm_version_is_verified_only_beside_its_torch_build() {
    let table = [("1.2.1", "2.9.1+cu130"), ("1.4.0rc1", "2.10.0+cu134")];
    let verified = |version: &str, torch: Option<&str>| {
        is_verified_with_torch_in(&table, Engine::TensorrtLlm, version, torch)
    };
    assert!(verified("1.2.1", Some("2.9.1+cu130")));
    assert!(verified("1.4.0rc1", Some("2.10.0+cu134")));
    assert!(
        !verified("1.2.1", Some("2.9.1+cu128")),
        "another torch build"
    );
    assert!(
        !verified("1.2.1", Some("2.10.0+cu134")),
        "another entry's torch"
    );
    assert!(!verified("1.2.1", None), "no torch recorded");
    assert!(
        !verified("1.3.0rc1", Some("2.9.1+cu130")),
        "an unlisted version"
    );
    // A version alone never counts, whatever the general table holds.
    assert!(!is_verified_in(
        &[(Engine::TensorrtLlm, "1.2.1")],
        Engine::TensorrtLlm,
        "1.2.1"
    ));
    // Every other engine ignores torch.
    assert!(is_verified_with_torch_in(
        &table,
        Engine::Vllm,
        "0.29.0",
        None
    ));
    assert!(!is_verified_with_torch_in(
        &table,
        Engine::Vllm,
        "1.2.1",
        Some("2.9.1+cu130")
    ));
    // Shipped: no entry yet, so every version lists custom.
    assert!(TENSORRT_LLM_VERIFIED.is_empty());
    assert!(!is_verified_with_torch(
        Engine::TensorrtLlm,
        "1.2.1",
        Some("2.9.1+cu130")
    ));
    let profile = serde_json::json!({"companions": {"torch": "2.9.1+cu130"}});
    assert!(listed_custom(Some(Engine::TensorrtLlm), "1.2.1", &profile));
    assert!(listed_custom(None, "1.2.1", &profile), "an unknown kind");
    assert!(!listed_custom(Some(Engine::Vllm), "0.29.0", &profile));
}

// T41 T49 (ADR 0039 §3, ADR 0038 §2): a host listing reads a native
// TensorFold profile against the native certified set, never the 0.6 set.
#[test]
fn a_listed_native_tensorfold_profile_is_read_against_its_own_set() {
    let native = serde_json::json!({"engine": "tensorfold", "line": "native"});
    let python = serde_json::json!({"engine": "tensorfold"});
    assert!(listed_custom(Some(Engine::Tensorfold), "0.6.6", &native));
    assert!(!listed_custom(Some(Engine::Tensorfold), "0.6.6", &python));
    for version in ["1.0.0", "1.1.5"] {
        assert_eq!(
            listed_custom(Some(Engine::Tensorfold), version, &native),
            !capyctl_config::tensorfold_native::is_certified(version)
        );
    }
}

// T49 T14 (ADR 0038 §2): a TensorRT-LLM profile records its companion
// versions and deep park disabled, passes the resolution rules and the
// engines file's schema, and an unlisted version is written all the same;
// companions on another engine, an unknown companion or a malformed version
// are refused.
#[test]
fn a_tensorrt_llm_profile_records_its_companions() {
    let companions: std::collections::BTreeMap<String, String> = [
        ("torch", "2.9.1+cu130"),
        ("tensorrt", "10.14.1.48"),
        ("flashinfer-python", "0.6.4"),
        ("transformers", "4.57.3"),
        ("mpi4py", "4.1.1"),
    ]
    .into_iter()
    .map(|(name, version)| (name.to_owned(), version.to_owned()))
    .collect();
    let mut profile = profile_document(&ProfileSpec {
        build_fingerprint: "9.9.9".into(),
        deep_park: false,
        ..spec(Engine::TensorrtLlm)
    });
    put_companions(&mut profile, &companions);
    assert_eq!(profile["engine"], "tensorrt-llm");
    assert_eq!(profile["security"]["deep_park"], "disabled");
    assert_eq!(profile["companions"]["torch"], "2.9.1+cu130");
    check_profile("tensorrt-llm", &profile).unwrap();
    let text = serde_json::json!({"schema_version": 1, "kind": "engines",
        "runtime_profiles": {"tensorrt-llm": profile.clone()}})
    .to_string();
    EnginesFile::parse(Path::new("engines.yaml"), &text).unwrap();
    // Nothing recorded: the field is left out.
    let mut bare = profile_document(&spec(Engine::Vllm));
    put_companions(&mut bare, &Default::default());
    assert!(bare.get("companions").is_none());
    let mut on_vllm = profile.clone();
    on_vllm["engine"] = "vllm".into();
    on_vllm["executable"] = "/home/u/venv/bin/vllm".into();
    let mut unknown = profile.clone();
    unknown["companions"] = serde_json::json!({"numpy": "1.26.4"});
    let mut malformed = profile.clone();
    malformed["companions"] = serde_json::json!({"torch": "2.9.1 cu130"});
    for (bad, what) in [
        (on_vllm, "another engine"),
        (unknown, "an unknown companion"),
        (malformed, "a malformed version"),
    ] {
        let error = check_profile("tensorrt-llm", &bad).unwrap_err();
        assert_eq!(error.path, "runtime_profiles.companions", "{what}: {error}");
    }
}

// T04 T44, ADR 0018 amendment A4: a one-time copy, preserving bytes and
// revision, owned by the state directory's owner at 0600, for both files. The
// old file is left exactly as it was, so a second role with another state
// directory, or an older release, still finds it.
#[test]
fn migration_copies_both_engines_files_once_and_leaves_the_old_ones() {
    use std::os::unix::fs::MetadataExt;
    let root = tempfile::tempdir().unwrap();
    let old_dir = root.path().join("config");
    std::fs::create_dir(&old_dir).unwrap();
    let legacy = old_dir.join(ENGINES_FILE);
    let original = "# capyctl-document-revision: 42\noriginal bytes\n";
    for name in [ENGINES_FILE, CUSTOM_ENGINES_FILE] {
        std::fs::write(old_dir.join(name), original).unwrap();
        std::fs::set_permissions(old_dir.join(name), std::fs::Permissions::from_mode(0o640))
            .unwrap();
    }
    for role in ["first-state", "second-state"] {
        let state = root.path().join(role);
        let lock = lock_engines(&engines_path(&state)).unwrap();
        let notices = migrate_engines(&lock, &legacy).unwrap();
        assert_eq!(notices.len(), 2);
        assert!(notices.iter().all(|message| message.contains("copied")));
        let owner = std::fs::metadata(&state).unwrap();
        for name in [ENGINES_FILE, CUSTOM_ENGINES_FILE] {
            let text = std::fs::read_to_string(state.join(name)).unwrap();
            assert_eq!(text, original);
            assert_eq!(revision_of(&text), 42);
            let metadata = std::fs::metadata(state.join(name)).unwrap();
            assert_eq!((metadata.uid(), metadata.gid()), (owner.uid(), owner.gid()));
            assert_eq!(metadata.mode() & 0o777, 0o600);
            let old = std::fs::metadata(old_dir.join(name)).unwrap();
            assert_eq!(
                std::fs::read_to_string(old_dir.join(name)).unwrap(),
                original
            );
            assert_eq!(old.mode() & 0o777, 0o640);
        }
        assert!(migrate_engines(&lock, &legacy).unwrap().is_empty());
    }
}

// T04 T44, ADR 0018 amendment A4: the state copy wins independently for
// each file, and the old file is never read or changed again.
#[test]
fn migration_keeps_state_files_and_leaves_legacy_files_untouched() {
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("etc");
    let state = root.path().join("state");
    std::fs::create_dir(&old).unwrap();
    let lock = lock_engines(&engines_path(&state)).unwrap();
    for name in [ENGINES_FILE, CUSTOM_ENGINES_FILE] {
        std::fs::write(old.join(name), "old").unwrap();
        std::fs::write(state.join(name), "state").unwrap();
    }
    assert!(migrate_engines(&lock, &engines_path(&old))
        .unwrap()
        .is_empty());
    for name in [ENGINES_FILE, CUSTOM_ENGINES_FILE] {
        assert_eq!(std::fs::read_to_string(old.join(name)).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(state.join(name)).unwrap(), "state");
    }
}

// T04, ADR 0018 amendment A4: no old file means no file is invented.
#[test]
fn migration_without_legacy_files_is_a_noop() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let lock = lock_engines(&engines_path(&state)).unwrap();
    assert!(
        migrate_engines(&lock, &root.path().join("absent/engines.yaml"))
            .unwrap()
            .is_empty()
    );
    assert!(!engines_path(&state).exists());
    assert!(!custom_engines_beside(&engines_path(&state)).exists());
}

// T04 T44, ADR 0018 amendment A4: packaged /etc may be read-only to the
// service. A durable private copy replaces the old file as authority.
#[test]
fn migration_copies_from_read_only_directory_and_later_state_wins() {
    use std::os::unix::fs::MetadataExt;
    // Root bypasses chmod's directory write restriction.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("etc");
    let state = root.path().join("state");
    std::fs::create_dir(&old).unwrap();
    for name in [ENGINES_FILE, CUSTOM_ENGINES_FILE] {
        std::fs::write(
            old.join(name),
            "# capyctl-document-revision: 19\noriginal\n",
        )
        .unwrap();
    }
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o500)).unwrap();
    let lock = lock_engines(&engines_path(&state)).unwrap();
    let notices = migrate_engines(&lock, &engines_path(&old)).unwrap();
    assert_eq!(notices.len(), 2);
    assert!(notices
        .iter()
        .all(|text| text.contains("copied") && text.contains("can be deleted")));
    let owner = std::fs::metadata(&state).unwrap();
    for name in [ENGINES_FILE, CUSTOM_ENGINES_FILE] {
        assert_eq!(
            std::fs::read(old.join(name)).unwrap(),
            std::fs::read(state.join(name)).unwrap()
        );
        let metadata = std::fs::metadata(state.join(name)).unwrap();
        assert_eq!((metadata.uid(), metadata.gid()), (owner.uid(), owner.gid()));
        assert_eq!(metadata.mode() & 0o777, 0o600);
        std::fs::write(state.join(name), "authoritative").unwrap();
    }
    assert!(migrate_engines(&lock, &engines_path(&old))
        .unwrap()
        .is_empty());
    assert_eq!(
        std::fs::read_to_string(engines_path(&state)).unwrap(),
        "authoritative"
    );
    std::fs::set_permissions(old, std::fs::Permissions::from_mode(0o700)).unwrap();
}

// T58 / ADR 0044 §4: provenance is optional and cannot replace the build identity.
#[test]
fn t56_receipt_provenance_is_optional_closed_and_validated() {
    let mut profile = profile_document(&spec(Engine::Vllm));
    assert!(profile.get("install_receipt").is_none());
    let fingerprint = profile["build_fingerprint"].clone();
    profile["install_receipt"] = serde_json::json!(InstallReceipt {
        operation_id: "install-a".into(),
        directory: "/home/me/installs/install-a".into(),
        spec_digest: "a".repeat(64),
        plan_digest: "b".repeat(64),
        receipt_sha256: "c".repeat(64),
    });
    check_profile("installed", &profile).unwrap();
    assert_eq!(profile["build_fingerprint"], fingerprint);
    let body = serde_json::json!({"kind":"engines","schema_version":1,"runtime_profiles":{"installed":profile}});
    let parsed = EnginesFile::parse(Path::new("engines.yaml"), &body.to_string()).unwrap();
    assert_eq!(
        parsed.profiles["installed"]["install_receipt"]["operation_id"],
        "install-a"
    );
    let mut invalid = profile.clone();
    invalid["install_receipt"]["plan_digest"] = "not-a-digest".into();
    assert!(check_profile("invalid", &invalid).is_err());
    let mut unknown = body;
    unknown["runtime_profiles"]["installed"]["install_receipt"]["approved"] = true.into();
    assert!(EnginesFile::parse(Path::new("engines.yaml"), &unknown.to_string()).is_err());
}
