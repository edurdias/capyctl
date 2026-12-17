//! T45 (ADR 0033 §1): LMCache measured for `engine add` and checked by shape
//! at launch, against fake environments built from excerpts of the real
//! LMCache 0.5.6/0.5.7/0.5.8/0.6.0rc1, vLLM 0.32.0/0.33.0/0.34.0rc1/0.34.0/0.35.0 and SGLang 0.5.22/0.5.23 sources
//! (`tests/fixtures/lmcache`). CPU tests only; they are not qualification.

use keystone_agent::installation::InstallationMeasurer;
use keystone_agent::lmcache_install::{
    check_lmcache, measure_lmcache, LmcacheCheckFailure, LmcacheInstall,
};
use keystone_config::effective::Residency;
use keystone_config::engine_policy::Engine;
use keystone_config::lmcache::{LmcacheOffReason, LmcacheRegistration, TransferMode};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/lmcache");

const ENTRY_POINTS: &str = "[console_scripts]\n\
lmcache = lmcache.cli.main:main\n\
lmcache_controller = lmcache.v1.api_server.__main__:main\n\
lmcache_server = lmcache.v1.server.__main__:main\n";

fn residency_for_transfer(transfer: TransferMode) -> Residency {
    match transfer {
        TransferMode::LmcacheDriven => Residency::RestartOnly,
        TransferMode::EngineDriven => Residency::Deep,
    }
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A virtual environment with the engine and a versioned LMCache fixture. Every program in
/// `bin` (the interpreter included) records that it ran and fails, so a
/// check that executed anything is caught.
struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    site: PathBuf,
    engine: Engine,
    measurer: InstallationMeasurer,
}

impl Env {
    fn new(engine: Engine) -> Self {
        Self::with_lmcache(engine, "0.5.6")
    }

    fn with_lmcache(engine: Engine, version: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("venv");
        let site = root.join("lib/python3.12/site-packages");
        std::fs::create_dir_all(&site).unwrap();
        std::fs::write(root.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let marker = root.join("executed");
        for program in ["python3", "vllm", "lmcache"] {
            let path = root.join("bin").join(program);
            std::fs::write(
                &path,
                format!("#!/bin/sh\ntouch '{}'\nexit 97\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let engine_fixture = match engine {
            Engine::Vllm => "vllm-0.32.0",
            Engine::Sglang => "sglang-0.5.22",
            _ => "vllm-0.32.0",
        };
        copy_tree(&Path::new(FIXTURES).join(engine_fixture), &site);
        // T45: compose the existing connector excerpts with the real
        // versioned sleep/reset shape, rather than inventing a safe reset.
        match engine {
            Engine::Vllm => copy_tree(
                &Path::new(FIXTURES).join(match version {
                    "0.6.0rc1" => "vllm-0.35.0",
                    "0.5.8" => "vllm-0.34.0",
                    _ => "vllm-0.34.0rc1",
                }),
                &site,
            ),
            Engine::Sglang => {
                let relative =
                    "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py";
                let mut text = std::fs::read_to_string(site.join(relative)).unwrap();
                text.push_str(
                    &std::fs::read_to_string(
                        Path::new(FIXTURES).join("sglang-0.5.23").join(relative),
                    )
                    .unwrap(),
                );
                std::fs::write(site.join(relative), text).unwrap();
            }
            _ => {}
        }
        copy_tree(
            &Path::new(FIXTURES).join(format!("lmcache-{version}")),
            &site,
        );
        let env = Self {
            _dir: dir,
            root,
            site,
            engine,
            measurer: InstallationMeasurer::new(),
        };
        env.set_version(version);
        env
    }

    fn executable(&self) -> PathBuf {
        match self.engine {
            Engine::Vllm => self.root.join("bin/vllm"),
            _ => self.root.join("bin/python3"),
        }
    }

    /// The dist-info of `version`, the only one.
    fn set_version(&self, version: &str) {
        for entry in std::fs::read_dir(&self.site).unwrap() {
            let name = entry.unwrap().file_name();
            let name = name.to_string_lossy();
            if name.starts_with("lmcache-") && name.ends_with(".dist-info") {
                std::fs::remove_dir_all(self.site.join(name.as_ref())).unwrap();
            }
        }
        let dist = self.site.join(format!("lmcache-{version}.dist-info"));
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(
            dist.join("METADATA"),
            format!("Metadata-Version: 2.4\nName: lmcache\nVersion: {version}\n"),
        )
        .unwrap();
        std::fs::write(dist.join("entry_points.txt"), ENTRY_POINTS).unwrap();
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.site.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// Replace `from` (which must be there) by `to` in one file.
    fn edit(&self, relative: &str, from: &str, to: &str) {
        let path = self.site.join(relative);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{relative} holds no {from:?}");
        std::fs::write(&path, text.replace(from, to)).unwrap();
    }

    fn remove(&self, relative: &str) {
        std::fs::remove_file(self.site.join(relative)).unwrap();
    }

    fn register(&self) -> LmcacheRegistration {
        let measured = measure_lmcache(&self.measurer, &self.executable())
            .unwrap()
            .expect("LMCache is installed");
        self.assert_nothing_ran();
        measured.registration()
    }

    /// The check of a launch with `lmcache_driven` transfer (a
    /// `restart_only` launch today, ADR 0034 §1).
    fn check(
        &self,
        registered: Option<&LmcacheRegistration>,
    ) -> Result<LmcacheInstall, LmcacheCheckFailure> {
        self.check_as(registered, TransferMode::LmcacheDriven)
    }

    /// The check of a launch rendering `transfer`.
    fn check_as(
        &self,
        registered: Option<&LmcacheRegistration>,
        transfer: TransferMode,
    ) -> Result<LmcacheInstall, LmcacheCheckFailure> {
        let result = check_lmcache(
            &self.measurer,
            self.engine,
            &self.executable(),
            registered,
            residency_for_transfer(transfer),
        );
        self.assert_nothing_ran();
        result
    }

    /// The check with a registration of what is there now.
    fn check_registered(&self) -> Result<LmcacheInstall, LmcacheCheckFailure> {
        self.check_registered_as(TransferMode::LmcacheDriven)
    }

    fn check_registered_as(
        &self,
        transfer: TransferMode,
    ) -> Result<LmcacheInstall, LmcacheCheckFailure> {
        let registration = self.register();
        self.check_as(Some(&registration), transfer)
    }

    fn assert_nothing_ran(&self) {
        assert!(
            !self.root.join("executed").exists(),
            "the check executed a program of the environment"
        );
    }
}

fn check_failed(env: &Env) -> String {
    check_failed_as(env, TransferMode::LmcacheDriven)
}

fn check_failed_as(env: &Env, transfer: TransferMode) -> String {
    let failure = env.check_registered_as(transfer).unwrap_err();
    assert_eq!(failure.reason, LmcacheOffReason::CheckFailed, "{failure}");
    assert!(
        !failure.detail.contains(&*env.root.to_string_lossy()),
        "{failure}"
    );
    failure.detail
}

const BOTH_MODES: [TransferMode; 2] = [TransferMode::LmcacheDriven, TransferMode::EngineDriven];

// T45 (ADR 0033 §1): vLLM's connector with LMCache 0.5.6 passes, reports the
// version and the digest `engine add` records, and no drift.
#[test]
fn lmcache_check_passes_on_vllm_with_lmcache_056() {
    let env = Env::new(Engine::Vllm);
    let registration = env.register();
    assert_eq!(registration.version, "0.5.6");
    assert!(
        registration.digest.starts_with("sha256:"),
        "{registration:?}"
    );
    let install = env.check(Some(&registration)).unwrap();
    assert_eq!(install.version, "0.5.6");
    assert_eq!(install.digest, registration.digest);
    assert!(!install.drifted);
    // T45 (ADR 0034 §1): compose its connector with the recognized
    // 0.34.0rc1 sleep chain for engine-driven parking.
    let install = env
        .check_as(Some(&registration), TransferMode::EngineDriven)
        .unwrap();
    assert!(!install.drifted);
}

// T45 (ADR 0033 §1, owner input 2026-10-22): SGLang 0.5.22 with LMCache
// 0.5.6 passes: the unified connector threads `cache_salt` end to end.
// The legacy SGLang connector files present in 0.5.6 are fine unused.
#[test]
fn lmcache_check_passes_on_sglang_0522_with_lmcache_056() {
    let env = Env::new(Engine::Sglang);
    env.write(
        "lmcache/integration/sglang/sglang_adapter.py",
        "class LMCacheConnector:\n    pass\n",
    );
    env.write(
        "lmcache/integration/sglang/multi_process_adapter.py",
        "class LMCacheMPConnector:\n    pass\n",
    );
    for transfer in BOTH_MODES {
        let install = env.check_registered_as(transfer).unwrap();
        assert_eq!(install.version, "0.5.6");
        assert!(!install.drifted);
    }
}

// T45 (ADR 0033 §5, ADR 0034 §1): both real release shapes preserve salt
// isolation for both engines and both transfer modes, without executing Python.
#[test]
fn lmcache_versioned_source_fixtures_preserve_salt() {
    for version in ["0.5.6", "0.5.7", "0.5.8"] {
        for engine in [Engine::Vllm, Engine::Sglang] {
            let env = Env::with_lmcache(engine, version);
            let registration = env.register();
            assert_eq!(registration.version, version);
            for transfer in BOTH_MODES {
                let install = env.check_as(Some(&registration), transfer).unwrap();
                assert_eq!(install.version, version);
                assert_eq!(install.digest, registration.digest);
                assert!(!install.drifted);
            }
        }
    }
}

// T45 (ADR 0034, 2026-12-01): the relocated key, identity and both server
// conversions must preserve salt. The old compatibility stub cannot stand in
// for a missing or damaged canonical class.
#[test]
fn lmcache_058_refuses_dropped_salt_in_relocated_and_grouped_paths() {
    const API: &str = "lmcache/v1/distributed/api.py";
    const IPC: &str = "lmcache/v1/common/custom_types.py";
    const CONNECTOR: &str = "lmcache/integration/sglang/unified_lmcache_mp_connector.py";
    for (file, from, to) in [
        (IPC, "    cache_salt: str = \"\"\n", ""),
        (
            IPC,
            "            cache_salt=cache_salt,\n",
            "            cache_salt=\"\",\n",
        ),
        (API, "return self.identity.cache_salt", "return \"\""),
        (
            API,
            "cache_salt=cache_salt if cache_salt is not None else \"\",",
            "cache_salt=\"\",",
        ),
        (
            API,
            "                cache_salt=cache_salt,\n",
            "                cache_salt=\"\",\n",
        ),
        (
            API,
            "                            cache_salt=ipc_key.cache_salt,\n",
            "                            cache_salt=\"\",\n",
        ),
        (
            API,
            "def ipc_key_to_grouped_object_keys(",
            "def unrecognized_grouped_object_keys(",
        ),
        (
            CONNECTOR,
            "            cache_salt=operation.cache_salt,\n",
            "            cache_salt=\"\",\n",
        ),
    ] {
        for engine in [Engine::Vllm, Engine::Sglang] {
            if engine == Engine::Vllm
                && (file == CONNECTOR || (file == IPC && from.contains("cache_salt=cache_salt")))
            {
                continue;
            }
            for transfer in BOTH_MODES {
                let env = Env::with_lmcache(engine, "0.5.8");
                env.edit(file, from, to);
                let detail = check_failed_as(&env, transfer);
                assert!(detail.contains("no cache_salt support"), "{file}: {detail}");
            }
        }
    }
    for engine in [Engine::Vllm, Engine::Sglang] {
        let env = Env::with_lmcache(engine, "0.5.8");
        env.remove(IPC);
        let detail = check_failed(&env);
        assert!(detail.contains(IPC), "{detail}");
    }
}

// T45 (ADR 0034): upgrading only LMCache does not turn vLLM 0.33 sleep
// into a preserving API. Stable vLLM 0.34 and SGLang 0.5.23 retain their
// recognized preserving arms; missing engine hops still fail closed.
#[test]
fn lmcache_058_retains_the_engine_sleep_guards() {
    for engine in [Engine::Vllm, Engine::Sglang] {
        let env = Env::with_lmcache(engine, "0.5.8");
        let registration = env.register();
        for residency in [Residency::Deep, Residency::HostBacked] {
            let install = check_lmcache(
                &env.measurer,
                engine,
                &env.executable(),
                Some(&registration),
                residency,
            )
            .unwrap();
            assert_eq!(install.vllm_preserves_lmcache, engine == Engine::Vllm);
        }
        if engine == Engine::Vllm {
            copy_tree(&Path::new(FIXTURES).join("vllm-0.33.0"), &env.site);
        } else {
            env.edit(
                "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py",
                "connector.end_all_sessions()",
                "connector.clear()",
            );
        }
        for residency in [Residency::Deep, Residency::HostBacked] {
            let failure = check_lmcache(
                &env.measurer,
                engine,
                &env.executable(),
                Some(&registration),
                residency,
            )
            .unwrap_err();
            assert_eq!(failure.reason, LmcacheOffReason::SleepClearsCache);
        }
        env.check(Some(&registration)).unwrap();
    }
}

// T45 (ADR 0033 §5): accepting the 0.5.7 identity and factory shapes must
// not accept a salt dropped at any new hop, including the factory's return.
#[test]
fn lmcache_057_refuses_dropped_salt() {
    const API: &str = "lmcache/v1/distributed/api.py";
    const IPC: &str = "lmcache/v1/multiprocess/custom_types.py";
    const CONNECTOR: &str = "lmcache/integration/sglang/unified_lmcache_mp_connector.py";
    let cases = [
        (API, "    cache_salt: str = \"\"\n", ""),
        (API, "    identity: ObjectKeyIdentity\n", ""),
        (API, "return self.identity.cache_salt", "return \"\""),
        (
            API,
            "    @property\n    def cache_salt(self)",
            "    def cache_salt(self)",
        ),
        (
            API,
            "cache_salt=cache_salt if cache_salt is not None else \"\",",
            "cache_salt=\"\",",
        ),
        (
            API,
            "cache_salt=cache_salt\n                if cache_salt is not None\n                else identity.cache_salt,",
            "cache_salt=\"\",",
        ),
        (
            API,
            "object.__setattr__(self, \"identity\", identity)",
            "object.__setattr__(self, \"identity\", None)",
        ),
        (API, "    cache_salt = ipc_key.cache_salt\n", "    cache_salt = \"\"\n"),
        (API, "                cache_salt=cache_salt,\n", ""),
        (IPC, "    cache_salt: str = \"\"\n", ""),
        (IPC, "            cache_salt=cache_salt,\n", "            cache_salt=\"\",\n"),
        (
            CONNECTOR,
            "            cache_salt=operation.cache_salt,\n",
            "            cache_salt=\"\",\n",
        ),
    ];
    for (file, from, to) in cases {
        for engine in [Engine::Vllm, Engine::Sglang] {
            if engine == Engine::Vllm
                && (file == CONNECTOR || (file == IPC && from.contains("cache_salt=cache_salt")))
            {
                continue;
            }
            for transfer in BOTH_MODES {
                let env = Env::with_lmcache(engine, "0.5.7");
                env.edit(file, from, to);
                let detail = check_failed_as(&env, transfer);
                assert!(detail.contains("no cache_salt support"), "{file}: {detail}");
            }
        }
    }
}

/// A later 0.5.x release, reshaped where a release may reshape: quoted
/// differently, keys built in another method, other names around.
fn later_lmcache(env: &Env) {
    env.set_version("0.5.9");
    env.edit(
        "lmcache/v1/multiprocess/config.py",
        "\"--http-port\"",
        "'--http-port'",
    );
    env.edit(
        "lmcache/v1/distributed/config.py",
        "\"--eviction-policy\",",
        "'--eviction-policy',",
    );
    env.edit(
        "lmcache/v1/distributed/api.py",
        "    cache_salt = ipc_key.cache_salt\n",
        "    salt = ipc_key.cache_salt\n",
    );
    env.edit(
        "lmcache/v1/distributed/api.py",
        "cache_salt=cache_salt,",
        "cache_salt=salt,",
    );
}

// T45 (ADR 0033 §1): a later 0.5.x release whose text is reshaped still
// passes for both engines.
#[test]
fn lmcache_check_passes_on_a_later_05_release() {
    for engine in [Engine::Vllm, Engine::Sglang] {
        let env = Env::new(engine);
        later_lmcache(&env);
        if engine == Engine::Sglang {
            env.edit(
                "lmcache/integration/sglang/unified_lmcache_mp_connector.py",
                "            cache_salt=operation.cache_salt,\n",
                "            cache_salt=(\n                operation.cache_salt\n            ),\n",
            );
        }
        for transfer in BOTH_MODES {
            let install = env.check_registered_as(transfer).unwrap();
            assert_eq!(install.version, "0.5.9");
        }
    }
}

// T45 (ADR 0033 §§1–2): a later SGLang shape passes: its options declared in
// `server_args.py`, the registry branching with `elif` and importing the
// unified radix cache module whole, the salt passed as `cache_salt=`.
#[test]
fn lmcache_check_passes_on_a_later_sglang_shape() {
    let env = Env::new(Engine::Sglang);
    env.remove("sglang/srt/arg_groups/fields/memory.py");
    env.write(
        "sglang/srt/server_args.py",
        "@dataclasses.dataclass\nclass ServerArgs:\n    enable_lmcache: bool = False\n    \
         lmcache_config_file: Optional[str] = None\n",
    );
    env.edit(
        "sglang/srt/mem_cache/registry.py",
        "    if get_memory().enable_lmcache:\n        from sglang.srt.mem_cache.storage.lmcache.lmcache_unified_radix_cache import (\n            LMCacheUnifiedRadixCache,\n        )\n",
        "    if False:\n        pass\n    elif get_memory().enable_lmcache:\n        import sglang.srt.mem_cache.storage.lmcache.lmcache_unified_radix_cache as unified\n        LMCacheUnifiedRadixCache = unified.LMCacheUnifiedRadixCache\n",
    );
    env.edit(
        "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py",
        "build_cache_salt(\n                    req.cache_salt, req.extra_key\n                )",
        "build_cache_salt(None, req.extra_key)",
    );
    for transfer in BOTH_MODES {
        env.check_registered_as(transfer).unwrap();
    }
}

// T45 (ADR 0033 §1): each missing file fails `check_failed`, naming it.
#[test]
fn lmcache_check_names_each_missing_file() {
    let common = [
        "lmcache/v1/multiprocess/config.py",
        "lmcache/v1/distributed/config.py",
        "lmcache/cli/commands/server.py",
        "lmcache/cli/main.py",
        "lmcache/v1/multiprocess/custom_types.py",
        "lmcache/v1/distributed/api.py",
    ];
    let vllm = [
        "lmcache/integration/vllm/lmcache_mp_connector.py",
        "lmcache/integration/vllm/lmcache_mp_metadata.py",
        "vllm/config/kv_transfer.py",
    ];
    let sglang = [
        "lmcache/integration/sglang/unified_lmcache_mp_connector.py",
        "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py",
        "sglang/srt/mem_cache/registry.py",
    ];
    for (engine, specific) in [(Engine::Vllm, &vllm), (Engine::Sglang, &sglang)] {
        for file in common.iter().chain(specific.iter()) {
            for transfer in BOTH_MODES {
                let env = Env::new(engine);
                env.remove(file);
                let detail = check_failed_as(&env, transfer);
                assert!(detail.contains(&format!("{file} is missing")), "{detail}");
            }
        }
    }
    // T45 (ADR 0034 §1): vLLM's multi-process adapter is needed only by a
    // launch with engine-driven transfer.
    let env = Env::new(Engine::Vllm);
    env.remove("lmcache/integration/vllm/vllm_multi_process_adapter.py");
    env.check_registered().unwrap();
    assert!(check_failed_as(&env, TransferMode::EngineDriven)
        .contains("lmcache/integration/vllm/vllm_multi_process_adapter.py is missing"));
    // The console script and its declaration.
    let env = Env::new(Engine::Vllm);
    std::fs::remove_file(env.root.join("bin/lmcache")).unwrap();
    assert!(check_failed(&env).contains("bin/lmcache (the console script) is missing"));
    let env = Env::new(Engine::Vllm);
    let dist = env.site.join("lmcache-0.5.6.dist-info/entry_points.txt");
    std::fs::write(
        &dist,
        "[console_scripts]\nlmcache_server = lmcache.v1.server.__main__:main\n",
    )
    .unwrap();
    assert!(check_failed(&env)
        .contains("lmcache-*.dist-info/entry_points.txt declares no lmcache console script"));
    // SGLang's options, in neither location.
    let env = Env::new(Engine::Sglang);
    env.remove("sglang/srt/arg_groups/fields/memory.py");
    let detail = check_failed(&env);
    for field in ["enable_lmcache", "lmcache_config_file"] {
        assert!(
            detail.contains(&format!("SGLang declares no {field} option")),
            "{detail}"
        );
    }
}

// T45 (ADR 0033 §3): each server option Keystone renders must be declared;
// each one missing is named.
#[test]
fn lmcache_check_names_each_missing_server_option() {
    let cases = [
        ("lmcache/v1/multiprocess/config.py", "\"--host\"", "--host"),
        ("lmcache/v1/multiprocess/config.py", "\"--port\"", "--port"),
        (
            "lmcache/v1/multiprocess/config.py",
            "\"--transport\"",
            "--transport",
        ),
        (
            "lmcache/v1/multiprocess/config.py",
            "\"--http-host\"",
            "--http-host",
        ),
        (
            "lmcache/v1/multiprocess/config.py",
            "\"--http-port\"",
            "--http-port",
        ),
        (
            "lmcache/v1/distributed/config.py",
            "\"--l1-size-gb\"",
            "--l1-size-gb",
        ),
        (
            "lmcache/v1/distributed/config.py",
            "\"--eviction-policy\"",
            "--eviction-policy",
        ),
        // T45 (ADR 0034 §4): rendered for every launch.
        (
            "lmcache/v1/distributed/config.py",
            "\"--eviction-trigger-watermark\"",
            "--eviction-trigger-watermark",
        ),
        (
            "lmcache/v1/distributed/config.py",
            "\"--eviction-ratio\"",
            "--eviction-ratio",
        ),
    ];
    for (file, declared, option) in cases {
        for transfer in BOTH_MODES {
            let env = Env::new(Engine::Vllm);
            env.edit(file, declared, "\"--renamed\"");
            let detail = check_failed_as(&env, transfer);
            assert!(
                detail.contains(&format!("{file} declares no {option} option")),
                "{detail}"
            );
        }
    }
    let env = Env::new(Engine::Vllm);
    env.edit(
        "lmcache/v1/distributed/config.py",
        "choices=[\"LRU\", ",
        "choices=[",
    );
    env.edit("lmcache/v1/distributed/config.py", "('LRU', ", "(");
    assert!(check_failed(&env).contains("declares no LRU eviction policy"));
    // `--no-l1-use-lazy` (eager L1, ADR 0033 §3, §6): a plain store-true
    // `--l1-use-lazy` has no negation and fails; an explicit
    // `--no-l1-use-lazy` option passes.
    let env = Env::new(Engine::Vllm);
    env.edit(
        "lmcache/v1/distributed/config.py",
        "action=argparse.BooleanOptionalAction,",
        "action=\"store_true\",",
    );
    assert!(check_failed(&env)
        .contains("lmcache/v1/distributed/config.py declares no --no-l1-use-lazy option"));
    env.edit(
        "lmcache/v1/distributed/config.py",
        "        \"--l1-use-lazy\",\n",
        "        \"--l1-use-lazy\",\n        \"--no-l1-use-lazy\",\n",
    );
    env.check_registered().unwrap();
    let env = Env::new(Engine::Vllm);
    env.edit(
        "lmcache/cli/commands/server.py",
        "            add_storage_manager_args(parser)\n",
        "",
    );
    env.edit(
        "lmcache/cli/commands/server.py",
        "from lmcache.v1.distributed.config import add_storage_manager_args\n",
        "\n",
    );
    assert!(check_failed(&env)
        .contains("lmcache/cli/commands/server.py does not compose add_storage_manager_args"));
}

// T45 (ADR 0033 §§1, 4): each missing class or field is named.
#[test]
fn lmcache_check_names_each_missing_class_and_field() {
    let env = Env::new(Engine::Vllm);
    env.edit(
        "lmcache/integration/vllm/lmcache_mp_connector.py",
        "class LMCacheMPConnector(",
        "class LMCacheConnectorV1(",
    );
    assert!(check_failed(&env).contains(
        "lmcache/integration/vllm/lmcache_mp_connector.py defines no class LMCacheMPConnector"
    ));
    let env = Env::new(Engine::Vllm);
    env.edit(
        "vllm/config/kv_transfer.py",
        "kv_connector_module_path:",
        "kv_connector_module:",
    );
    assert!(check_failed(&env).contains(
        "vllm/config/kv_transfer.py declares no kv_connector_module_path on KVTransferConfig"
    ));
    let env = Env::new(Engine::Sglang);
    env.edit(
        "lmcache/integration/sglang/unified_lmcache_mp_connector.py",
        "class UnifiedLMCacheMPConnector:",
        "class LMCacheMPConnector:",
    );
    assert!(check_failed(&env).contains("defines no class UnifiedLMCacheMPConnector"));
    for field in ["enable_lmcache", "lmcache_config_file"] {
        let env = Env::new(Engine::Sglang);
        env.edit(
            "sglang/srt/arg_groups/fields/memory.py",
            &format!("    {field}: A["),
            "    other: A[",
        );
        let detail = check_failed(&env);
        assert!(
            detail.contains(&format!("SGLang declares no {field} option")),
            "{detail}"
        );
    }
    let env = Env::new(Engine::Sglang);
    env.edit(
        "sglang/srt/mem_cache/registry.py",
        "if get_memory().enable_lmcache:",
        "if get_memory().enable_other_cache:",
    );
    assert!(check_failed(&env).contains(
        "sglang/srt/mem_cache/registry.py does not select lmcache_unified_radix_cache under enable_lmcache"
    ));
}

// T45 (ADR 0033 §5, owner input on LMCache issue 4825, 2026-10-22): SGLang
// is checked for salt support element by element, each named.
#[test]
fn lmcache_sglang_check_names_each_missing_salt_element() {
    let cases: [(&str, &str, &str, &str); 7] = [
        (
            "lmcache/integration/sglang/unified_lmcache_mp_connector.py",
            "            cache_salt=operation.cache_salt,\n",
            "",
            "unified_lmcache_mp_connector.py builds no IPCCacheServerKey with cache_salt=",
        ),
        (
            "lmcache/v1/multiprocess/custom_types.py",
            "    cache_salt: str = \"\"\n",
            "",
            "custom_types.py declares no cache_salt field on IPCCacheServerKey",
        ),
        (
            "lmcache/v1/distributed/api.py",
            "    cache_salt: str = \"\"\n",
            "",
            "api.py declares no cache_salt field on ObjectKey",
        ),
        (
            "lmcache/v1/distributed/api.py",
            "    cache_salt = ipc_key.cache_salt\n",
            "    cache_salt = \"\"\n",
            "api.py does not copy ipc_key.cache_salt into ObjectKey",
        ),
        (
            "lmcache/v1/distributed/api.py",
            "                cache_salt=cache_salt,\n",
            "",
            "api.py does not copy ipc_key.cache_salt into ObjectKey",
        ),
        (
            "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py",
            "            cache_salt=req.cache_salt,\n",
            "",
            "does not pass req.cache_salt to LMCache",
        ),
        (
            "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py",
            "from lmcache.integration.sglang.unified_lmcache_mp_connector import (",
            "from lmcache.integration.sglang.connector import (",
            "does not import lmcache.integration.sglang.unified_lmcache_mp_connector",
        ),
    ];
    for (file, from, to, named) in cases {
        let env = Env::new(Engine::Sglang);
        env.edit(file, from, to);
        if named.contains("req.cache_salt") {
            env.edit(
                file,
                "build_cache_salt(\n                    req.cache_salt, req.extra_key\n                )",
                "build_cache_salt(None, req.extra_key)",
            );
        }
        let detail = check_failed(&env);
        assert!(detail.contains(named), "{named}: {detail}");
        if !named.starts_with("does not import") {
            assert!(detail.contains("no cache_salt support"), "{detail}");
        }
    }
}

// T45 (ADR 0033 §5, owner input 2026-10-22): an SGLang whose LMCache radix
// cache uses the legacy connector (which drops the salt) fails, whichever
// legacy module and import form it uses, and so does a registry selecting
// the legacy radix cache.
#[test]
fn lmcache_sglang_legacy_path_fails() {
    const RADIX: &str = "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py";
    for legacy_import in [
        "from lmcache.integration.sglang.sglang_adapter import (\n    LMCacheLayerwiseConnector,\n)\n",
        "from lmcache.integration.sglang import multi_process_adapter\n",
        "import lmcache.integration.sglang.sglang_adapter as adapter\n",
    ] {
        let env = Env::new(Engine::Sglang);
        env.edit(RADIX, "import torch\n", &format!("import torch\n{legacy_import}"));
        let detail = check_failed(&env);
        assert!(
            detail.contains("no cache_salt support")
                && detail.contains("imports the legacy lmcache.integration.sglang."),
            "{detail}"
        );
    }
    let env = Env::new(Engine::Sglang);
    env.edit(
        "sglang/srt/mem_cache/registry.py",
        "        from sglang.srt.mem_cache.storage.lmcache.lmcache_unified_radix_cache import (\n            LMCacheUnifiedRadixCache,\n        )\n",
        "        from sglang.srt.mem_cache.storage.lmcache.lmcache_radix_cache import (\n            LMCRadixCache as LMCacheUnifiedRadixCache,\n        )\n",
    );
    assert!(check_failed(&env).contains("does not select lmcache_unified_radix_cache"));
}

// T45 (ADR 0033 §1, ADR 0034 amendment A5): LMCache below 0.5.6 (CVE-2026-105192)
// and minor lines outside 0.5.x/0.6.x fail `version_unsupported`, before anything else is read.
#[test]
fn lmcache_versions_outside_056_and_later_05_are_unsupported() {
    for version in ["0.5.5", "0.4.9", "0.7.0", "1.0.0"] {
        let env = Env::new(Engine::Vllm);
        let registration = env.register();
        env.set_version(version);
        let failure = env.check(Some(&registration)).unwrap_err();
        assert_eq!(
            failure.reason,
            LmcacheOffReason::VersionUnsupported,
            "{version}: {failure}"
        );
        assert!(failure.detail.contains(version), "{failure}");
    }
}

// T45 (ADR 0033 §1, LC6): an environment without LMCache is `not_installed`,
// and `engine add` records nothing for it.
#[test]
fn lmcache_absent_is_not_installed() {
    for engine in [Engine::Vllm, Engine::Sglang] {
        let env = Env::new(engine);
        std::fs::remove_dir_all(env.site.join("lmcache")).unwrap();
        assert_eq!(
            measure_lmcache(&env.measurer, &env.executable()).unwrap(),
            None
        );
        let stale = LmcacheRegistration::new("0.5.6", "sha256:00");
        for registered in [None, Some(&stale)] {
            let failure = env.check(registered).unwrap_err();
            assert_eq!(failure.reason, LmcacheOffReason::NotInstalled, "{failure}");
        }
    }
}

// T45 (ADR 0033 §1): LMCache installed after `engine add` (the profile has
// no registration) is `not_registered`; it is not loaded.
#[test]
fn lmcache_installed_after_registration_is_not_registered() {
    let env = Env::new(Engine::Sglang);
    let failure = env.check(None).unwrap_err();
    assert_eq!(failure.reason, LmcacheOffReason::NotRegistered, "{failure}");
    assert!(
        failure.detail.contains("register the engine again"),
        "{failure}"
    );
}

// T45 T14 (ADR 0033 §1, ADR 0008): a changed LMCache file is drift, reported
// with the measured digest for the caller's `installation_drift` policy; a
// new bytecode cache is not.
#[test]
fn lmcache_digest_drift_is_reported() {
    let env = Env::new(Engine::Vllm);
    let registration = env.register();
    env.write(
        "lmcache/v1/__pycache__/api.cpython-312.pyc",
        "bytecode the interpreter rewrites",
    );
    let unchanged = env.check(Some(&registration)).unwrap();
    assert!(!unchanged.drifted);
    assert_eq!(unchanged.digest, registration.digest);
    env.write("lmcache/v1/patched.py", "PATCHED = True\n");
    let drifted = env.check(Some(&registration)).unwrap();
    assert!(drifted.drifted);
    assert_ne!(drifted.digest, registration.digest);
    assert!(drifted.digest.starts_with("sha256:"));
    assert_eq!(drifted.version, "0.5.6");
}

// T45 (ADR 0033 §1, SPEC §8.1): the check takes no process tool and reads
// files only: every program of the environment (its interpreter included)
// would record that it ran, on a pass and on every failure path.
#[test]
fn lmcache_check_executes_nothing() {
    for engine in [Engine::Vllm, Engine::Sglang] {
        let env = Env::new(engine);
        env.check_registered().unwrap();
        env.check(None).unwrap_err();
        env.remove("lmcache/v1/distributed/api.py");
        env.check_registered().unwrap_err();
        env.set_version("0.7.0");
        env.check(None).unwrap_err();
        env.assert_nothing_ran();
    }
}

// T45 (ADR 0033 §2): the check is for vLLM and SGLang only.
#[test]
fn lmcache_check_refuses_engines_without_an_integration() {
    let env = Env::new(Engine::Vllm);
    let registration = env.register();
    for (engine, detail) in [
        (Engine::Llamacpp, "llama.cpp has no LMCache integration"),
        (Engine::Tensorfold, "TensorFold has no LMCache integration"),
        (
            Engine::Custom,
            "Keystone does not render options for a custom engine",
        ),
    ] {
        let failure = check_lmcache(
            &env.measurer,
            engine,
            &env.executable(),
            Some(&registration),
            Residency::Deep,
        )
        .unwrap_err();
        assert_eq!(failure.reason, LmcacheOffReason::EngineUnsupported);
        assert_eq!(failure.detail, detail);
    }
}

// T45 (ADR 0033 §1): an installation that is there but not one readable
// dist-info is recorded by nobody and fails the check, naming it.
#[test]
fn lmcache_without_one_dist_info_fails() {
    let env = Env::new(Engine::Vllm);
    let registration = env.register();
    std::fs::create_dir_all(env.site.join("lmcache-0.5.7.dist-info")).unwrap();
    assert!(measure_lmcache(&env.measurer, &env.executable()).is_err());
    let failure = env.check(Some(&registration)).unwrap_err();
    assert_eq!(failure.reason, LmcacheOffReason::CheckFailed);
    assert!(
        failure.detail.contains("no single lmcache-*.dist-info"),
        "{failure}"
    );
}

// T45 T21 T22 (ADR 0033 §1, ADR 0008): the host's launch-time check of a
// profile's LMCache, through the installation registry its launches use.
// Unchanged, it passes and the profile's status carries no LMCache drift.
// One installed LMCache file changed, the check measures another `sha256:`
// digest: the launch goes on under `warn`, is refused `installation_drift`
// under `refuse`, and the status the host reports carries the measured digest
// in `lmcache_observed_digest` until a check measures the registered digest
// again.
#[test]
fn a_drifted_lmcache_is_reported_in_the_profile_status() {
    use keystone_agent::installation::{InstallationDrift, InstallationRegistry};
    use keystone_protocol::pb;
    let env = Env::new(Engine::Vllm);
    let registration = env.register();
    let published = pb::RuntimeProfileStatus {
        name: "vllm-lmcache".into(),
        ..Default::default()
    };
    let registry = InstallationRegistry::from_inventory(&pb::ReportInventory {
        profiles: vec![published.clone()],
        ..Default::default()
    });
    let launch = |policy| {
        let verdict = registry.verify_lmcache(
            "vllm-lmcache",
            env.engine,
            &env.executable(),
            Some(&registration),
            Residency::RestartOnly,
            policy,
        );
        env.assert_nothing_ran();
        verdict
    };
    let status = || {
        let mut profiles = [published.clone()];
        registry.overlay(&mut profiles);
        let [profile] = profiles;
        profile.lmcache_observed_digest
    };

    let unchanged = launch(InstallationDrift::Refuse).unwrap().unwrap();
    assert!(!unchanged.drifted);
    assert_eq!(status(), "", "an unchanged LMCache shows no drift");

    let file = "lmcache/v1/multiprocess/config.py";
    let original = std::fs::read_to_string(env.site.join(file)).unwrap();
    env.write(file, &format!("{original}\n# patched after engine add\n"));
    let drifted = launch(InstallationDrift::Warn).unwrap().unwrap();
    assert!(drifted.drifted, "warn uses LMCache and shows the drift");
    assert_ne!(drifted.digest, registration.digest);
    let observed = status();
    assert_eq!(observed, drifted.digest);
    // The form the server accepts (`sha256:` and 64 lowercase hex digits).
    let hex = observed.strip_prefix("sha256:").expect("a sha256 digest");
    assert_eq!(hex.len(), 64, "{observed}");
    assert!(
        hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{observed}"
    );
    assert_eq!(
        launch(InstallationDrift::Refuse).unwrap_err(),
        "installation_drift"
    );
    assert_eq!(status(), observed, "a refused launch still shows the drift");

    env.write(file, &original);
    assert!(!launch(InstallationDrift::Refuse).unwrap().unwrap().drifted);
    assert_eq!(
        status(),
        "",
        "measured as registered again, the drift clears"
    );
}

// T45 (ADR 0034 §1): a launch that renders engine-driven transfer needs the
// server's `--supported-transfer-mode` with `engine_driven`, and the engine's
// connector reading `lmcache.mp.mp_transfer_mode` (vLLM's adapter through
// `ExtraConfigDefault` under the `lmcache.mp.` prefix, SGLang's unified
// connector by its key). A release without one fails `check_failed`
// naming it for such a launch only; a `restart_only` (lmcache-driven) launch
// on the same release still passes.
#[test]
fn lmcache_check_names_each_missing_engine_driven_piece() {
    const MP_CONFIG: &str = "lmcache/v1/multiprocess/config.py";
    const ADAPTER: &str = "lmcache/integration/vllm/vllm_multi_process_adapter.py";
    const CONNECTOR: &str = "lmcache/integration/sglang/unified_lmcache_mp_connector.py";
    let server = |env: &Env| {
        env.edit(
            MP_CONFIG,
            "choices=[\"lmcache_driven\", \"engine_driven\", \"auto\"],",
            "choices=[\"lmcache_driven\"],",
        )
    };
    let server_option =
        |env: &Env| env.edit(MP_CONFIG, "\"--supported-transfer-mode\"", "\"--mode\"");
    let vllm_member = |env: &Env| env.edit(ADAPTER, "    mp_transfer_mode = \"auto\"\n", "");
    let vllm_prefix = |env: &Env| {
        env.edit(
            ADAPTER,
            "_EXTRA_CONFIG_KEY_PREFIX = \"lmcache.mp.\"",
            "_EXTRA_CONFIG_KEY_PREFIX = \"lmcache.\"",
        )
    };
    let sglang_key = |env: &Env| {
        env.edit(
            CONNECTOR,
            "\"lmcache.mp.mp_transfer_mode\"",
            "\"lmcache.mp.transfer\"",
        )
    };
    let missing = format!(
        "{MP_CONFIG} declares no --supported-transfer-mode option with choice engine_driven"
    );
    type Removal<'a> = &'a dyn Fn(&Env);
    let cases: [(Engine, Removal, String); 7] = [
        (Engine::Vllm, &server, missing.clone()),
        (Engine::Vllm, &server_option, missing.clone()),
        (Engine::Sglang, &server, missing.clone()),
        (Engine::Sglang, &server_option, missing),
        (
            Engine::Vllm,
            &vllm_member,
            format!("{ADAPTER} declares no mp_transfer_mode in ExtraConfigDefault"),
        ),
        (
            Engine::Vllm,
            &vllm_prefix,
            format!("{ADAPTER} reads its extra configuration under no lmcache.mp. prefix"),
        ),
        (
            Engine::Sglang,
            &sglang_key,
            format!("{CONNECTOR} does not read lmcache.mp.mp_transfer_mode"),
        ),
    ];
    for (engine, remove, named) in cases {
        let env = Env::new(engine);
        remove(&env);
        let detail = check_failed_as(&env, TransferMode::EngineDriven);
        assert!(detail.contains(&named), "{engine:?}: {detail}");
        env.check_registered().unwrap();
    }
    // The choice's own list is read, not the option's help text, and a
    // reshaped call (single quotes, a tuple, comments) still passes.
    let env = Env::new(Engine::Vllm);
    env.edit(
        MP_CONFIG,
        "choices=[\"lmcache_driven\", \"engine_driven\", \"auto\"],",
        "choices=('lmcache_driven', 'auto'),",
    );
    assert!(check_failed_as(&env, TransferMode::EngineDriven).contains("with choice engine_driven"));
    env.edit(MP_CONFIG, "'auto')", "'engine_driven', 'auto')");
    env.check_registered_as(TransferMode::EngineDriven).unwrap();
    let env = Env::new(Engine::Sglang);
    env.edit(
        CONNECTOR,
        "get_extra_config_value(  # type: ignore[attr-defined]\n            \"lmcache.mp.mp_transfer_mode\", None\n        )",
        "get_extra_config_value('lmcache.mp.mp_transfer_mode', None)",
    );
    env.check_registered_as(TransferMode::EngineDriven).unwrap();
}

// T45 (ADR 0034, LC15 amendment): a sleep-based park must not erase the
// external cache. Restart parking does not call sleep and remains usable.
#[test]
fn sleep_that_clears_external_cache_refuses_lmcache_parking_only() {
    let env = Env::new(Engine::Vllm);
    copy_tree(&Path::new(FIXTURES).join("vllm-0.33.0"), &env.site);
    let registration = env.register();
    for residency in [Residency::Deep, Residency::HostBacked] {
        let failure = check_lmcache(
            &env.measurer,
            env.engine,
            &env.executable(),
            Some(&registration),
            residency,
        )
        .unwrap_err();
        assert_eq!(failure.reason, LmcacheOffReason::SleepClearsCache);
        assert!(
            failure
                .detail
                .contains("sleep clears the external LMCache cache"),
            "{failure}"
        );
    }
    env.check_registered().unwrap();
    // An unrecognized patch does not count as a supported preservation API.
    env.edit(
        "vllm/v1/engine/core.py",
        "self._reset_caches()",
        "self._reset_caches(reset_connector=False)",
    );
    assert_eq!(
        env.check_registered_as(TransferMode::EngineDriven)
            .unwrap_err()
            .reason,
        LmcacheOffReason::SleepClearsCache,
    );
}

// T45 (ADR 0034, 2026-11-11): recognize the real route-to-scheduler chain
// and its pending store drain. No version string or one-hop patch suffices.
#[test]
fn only_the_complete_vllm_preservation_chain_passes_sleep() {
    let env = Env::with_lmcache(Engine::Vllm, "0.5.7");
    let registered = env.register();
    for residency in [Residency::Deep, Residency::HostBacked] {
        let install = check_lmcache(
            &env.measurer,
            env.engine,
            &env.executable(),
            Some(&registered),
            residency,
        )
        .unwrap();
        assert!(install.vllm_preserves_lmcache);
    }
    assert!(!env.check_registered().unwrap().vllm_preserves_lmcache);
    for (file, from, to) in [
        (
            "vllm/entrypoints/serve/dev/sleep/api_router.py",
            "sleep(level, mode, reset_connector)",
            "sleep(level, mode, True)",
        ),
        (
            "vllm/v1/engine/async_llm.py",
            "sleep_async(level, mode, reset_connector)",
            "sleep_async(level, mode, True)",
        ),
        (
            "vllm/v1/engine/core_client.py",
            "\"sleep\", level, mode, reset_connector",
            "\"sleep\", level, mode, True",
        ),
        (
            "vllm/v1/engine/core.py",
            "reset_connector=reset_connector",
            "reset_connector=True",
        ),
        (
            "vllm/v1/engine/core.py",
            "while self.scheduler.has_requests() or self.batch_queue:",
            "while False:",
        ),
        (
            "vllm/v1/engine/core.py",
            "return not self.has_work()",
            "return True",
        ),
        (
            "vllm/v1/core/sched/scheduler.py",
            "self.connector.has_pending_push_work()",
            "False",
        ),
        (
            "vllm/v1/core/sched/scheduler.py",
            "self.has_finished_requests()",
            "False",
        ),
        (
            "vllm/v1/core/sched/scheduler.py",
            "if reset_connector:",
            "if True:",
        ),
    ] {
        let env = Env::new(Engine::Vllm);
        env.edit(file, from, to);
        assert_eq!(
            env.check_registered_as(TransferMode::EngineDriven)
                .unwrap_err()
                .reason,
            LmcacheOffReason::SleepClearsCache,
            "{file}: {from}",
        );
    }
    let env = Env::new(Engine::Vllm);
    env.remove("vllm/entrypoints/serve/dev/sleep/api_router.py");
    assert_eq!(
        env.check_registered_as(TransferMode::EngineDriven)
            .unwrap_err()
            .reason,
        LmcacheOffReason::SleepClearsCache,
    );
}

// T45 (ADR 0034): SGLang 0.5.23's non-clearing reset drains stores; an
// unknown or clearing reset stays sleep_clears_cache, but restart is unaffected.
#[test]
fn sglang_nonclearing_reset_passes_and_unknown_or_clearing_reset_fails() {
    const RADIX: &str = "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py";
    let env = Env::with_lmcache(Engine::Sglang, "0.5.7");
    assert!(
        !env.check_registered_as(TransferMode::EngineDriven)
            .unwrap()
            .vllm_preserves_lmcache
    );
    for (from, to) in [
        ("connector.end_all_sessions()", "connector.clear_cache()"),
        ("def reset(self)", "def unknown_reset(self)"),
        (
            "class LMCacheUnifiedRadixCache:",
            "class UnrelatedRadixCache:",
        ),
        (
            "connector.complete_store(pending.operation, synchronize=False)",
            "pass",
        ),
    ] {
        let env = Env::with_lmcache(Engine::Sglang, "0.5.7");
        env.edit(RADIX, from, to);
        assert_eq!(
            env.check_registered_as(TransferMode::EngineDriven)
                .unwrap_err()
                .reason,
            LmcacheOffReason::SleepClearsCache,
        );
        env.check_registered().unwrap();
    }
}

// T45 (ADR 0034 §1): the remote host's launch-time check, through the
// installation registry its launches use, checks the transfer mode the
// launch renders: a release without engine-driven transfer passes a
// lmcache-driven launch and fails an engine-driven one `check_failed`.
#[test]
fn the_registry_checks_the_transfer_mode_the_launch_renders() {
    use keystone_agent::installation::{InstallationDrift, InstallationRegistry};
    use keystone_protocol::pb;
    let env = Env::new(Engine::Vllm);
    env.edit(
        "lmcache/v1/multiprocess/config.py",
        "\"--supported-transfer-mode\"",
        "\"--mode\"",
    );
    let registration = env.register();
    let registry = InstallationRegistry::from_inventory(&pb::ReportInventory {
        profiles: vec![pb::RuntimeProfileStatus {
            name: "vllm-lmcache".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let launch = |transfer| {
        registry
            .verify_lmcache(
                "vllm-lmcache",
                env.engine,
                &env.executable(),
                Some(&registration),
                residency_for_transfer(transfer),
                InstallationDrift::Refuse,
            )
            .unwrap()
    };
    launch(TransferMode::LmcacheDriven).unwrap();
    let failure = launch(TransferMode::EngineDriven).unwrap_err();
    assert_eq!(failure.reason, LmcacheOffReason::CheckFailed);
    assert!(
        failure.detail.contains("--supported-transfer-mode"),
        "{failure}"
    );
    env.assert_nothing_ran();
}

// T45 (ADR 0034 / ADR 0018 amendment A6): vLLM 0.35.0 adds `reset_mm_cache`
// to `_finish_pause` and `_reset_caches` while retaining the full
// `reset_connector=false` drain-and-preserve chain. Mutating the chain still
// fails closed as `sleep_clears_cache`. CPU fixture only; not qualification.
#[test]
fn vllm_0350_sleep_chain_preserves_lmcache_and_mutations_fail_closed() {
    let env = Env::with_lmcache(Engine::Vllm, "0.5.8");
    copy_tree(&Path::new(FIXTURES).join("vllm-0.35.0"), &env.site);
    let pass = env
        .check_registered_as(TransferMode::EngineDriven)
        .expect("vLLM 0.35.0 sleep chain preserves LMCache");
    assert!(pass.vllm_preserves_lmcache);
    env.assert_nothing_ran();

    for (from, to) in [
        (
            "self._finish_pause(clear_cache, reset_connector, reset_mm_cache)",
            "self._finish_pause(clear_cache, True, reset_mm_cache)",
        ),
        (
            "engine._finish_pause(clear_cache, reset_connector, reset_mm_cache)",
            "engine._finish_pause(clear_cache, True, reset_mm_cache)",
        ),
        (
            "reset_connector=reset_connector, reset_mm_cache=reset_mm_cache",
            "reset_connector=True, reset_mm_cache=reset_mm_cache",
        ),
    ] {
        let env = Env::with_lmcache(Engine::Vllm, "0.5.8");
        copy_tree(&Path::new(FIXTURES).join("vllm-0.35.0"), &env.site);
        env.edit("vllm/v1/engine/core.py", from, to);
        assert_eq!(
            env.check_registered_as(TransferMode::EngineDriven)
                .unwrap_err()
                .reason,
            LmcacheOffReason::SleepClearsCache,
            "mutation should fail closed: {from}",
        );
    }
}

// T45 (ADR 0034 amendment A5): LMCache 0.6.0rc1 lifts the OpenTelemetry API
// cap and preserves every server, transfer-mode and cache_salt shape with vLLM
// 0.35.0, vLLM 0.34.0 and SGLang 0.5.23; salt-loss mutations still fail closed.
// CPU fixture only; not qualification.
#[test]
fn lmcache_060rc1_passes_with_vllm_0350_and_sglang_0523_and_refuses_dropped_salt() {
    for engine in [Engine::Vllm, Engine::Sglang] {
        let env = Env::with_lmcache(engine, "0.6.0rc1");
        let restart = env
            .check_registered_as(TransferMode::LmcacheDriven)
            .expect("0.6.0rc1 restart_only");
        assert_eq!(restart.version, "0.6.0rc1");
        assert!(!restart.vllm_preserves_lmcache);
        let park = env
            .check_registered_as(TransferMode::EngineDriven)
            .expect("0.6.0rc1 parking");
        assert_eq!(park.version, "0.6.0rc1");
        assert_eq!(park.vllm_preserves_lmcache, engine == Engine::Vllm);
        env.assert_nothing_ran();
    }
    // Salt loss in 0.6.0rc1's canonical key or either server conversion still fails closed.
    for (file, from, to) in [
        (
            "lmcache/v1/common/custom_types.py",
            "cache_salt: str = \"\"",
            "other_tag: str = \"\"",
        ),
        (
            "lmcache/v1/distributed/api.py",
            "cache_salt = ipc_key.cache_salt",
            "cache_salt = \"\"",
        ),
        (
            "lmcache/v1/distributed/api.py",
            "cache_salt=ipc_key.cache_salt,",
            "cache_salt=\"\",",
        ),
    ] {
        let env = Env::with_lmcache(Engine::Vllm, "0.6.0rc1");
        env.edit(file, from, to);
        assert_eq!(
            env.check_registered().unwrap_err().reason,
            LmcacheOffReason::CheckFailed,
            "salt drop should fail closed: {file}: {from}",
        );
    }
}

// T45 (ADR 0033 §3, ADR 0034 amendment A6): the server must offer the
// request transport Keystone renders for the registered version (ZMQ for
// 0.5.x, gRPC for 0.6.x), so a mismatch is refused before any server starts.
#[test]
fn lmcache_check_requires_the_transport_the_registered_version_renders() {
    const MP_CONFIG: &str = "lmcache/v1/multiprocess/config.py";
    for engine in [Engine::Vllm, Engine::Sglang] {
        // 0.6.0rc1 offers gRPC alone and passes.
        let env = Env::with_lmcache(engine, "0.6.0rc1");
        env.check_registered().expect("0.6.0rc1 offers grpc");
        env.edit(MP_CONFIG, "choices=(\"grpc\",),", "choices=(\"quic\",),");
        assert!(
            check_failed(&env).contains(&format!(
                "{MP_CONFIG} declares no --transport option with choice grpc"
            )),
            "0.6.0rc1 without grpc"
        );
        for version in ["0.5.6", "0.5.7", "0.5.8"] {
            let env = Env::with_lmcache(engine, version);
            env.check_registered().expect("0.5.x offers zmq");
            env.edit(
                MP_CONFIG,
                "choices=(\"zmq\", \"grpc\"),",
                "choices=(\"grpc\",),",
            );
            assert!(
                check_failed(&env).contains(&format!(
                    "{MP_CONFIG} declares no --transport option with choice zmq"
                )),
                "{version} without zmq"
            );
        }
    }
    // Each mutation keeps the fixture valid Python; the check must read it as argparse does.
    const HELP: &str = "Only grpc is supported.";
    let offers_grpc = |edits: &[(&str, &str)]| {
        let env = Env::with_lmcache(Engine::Vllm, "0.6.0rc1");
        for (from, to) in edits {
            env.edit(MP_CONFIG, from, to);
        }
        env.check_registered().is_ok()
    };
    // Formatting and a `#` inside a string change nothing.
    assert!(offers_grpc(&[(
        "choices=(\"grpc\",),",
        "choices = (\"grpc\",),"
    )]));
    assert!(offers_grpc(&[(HELP, "Transport #1: only grpc.")]));
    // A commented-out choice or declaration offers nothing.
    assert!(!offers_grpc(&[(
        "choices=(\"grpc\",),",
        "# choices=(\"grpc\",),\n        choices=(\"zmq\",),"
    )]));
    assert!(!offers_grpc(&[(
        "    mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),",
        "    # mp_group.add_argument(\"--transport\", choices=(\"grpc\",))\n    \
         mp_group.add_argument(\n        \"--transport\",\n        choices=(\"zmq\",),"
    )]));
    // Choices quoted in the help text are not the keyword argument.
    assert!(!offers_grpc(&[
        ("choices=(\"grpc\",),", "choices=(\"zmq\",),"),
        (HELP, "Was choices=('grpc',).")
    ]));
    // Another option's help text naming the flag declares nothing for it.
    assert!(!offers_grpc(&[(
        "    mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),",
        "    mp_group.add_argument(\n        \"--peer-transport\",\n        \
         choices=(\"grpc\",),\n        help=\"Pairs with \"\n        \"--transport\",\n    )\n    \
         mp_group.add_argument(\n        \"--transport\",\n        choices=(\"zmq\",),"
    )]));
    // Two declarations on different branches: neither is known to be the active one.
    assert!(!offers_grpc(&[(
        "    mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),",
        "    if False:\n        mp_group.add_argument(\"--transport\", choices=(\"grpc\",))\n    \
         mp_group.add_argument(\n        \"--transport\",\n        choices=(\"zmq\",),"
    )]));
    // A list that only starts a longer expression is not a plain declaration.
    assert!(!offers_grpc(&[(
        "choices=(\"grpc\",),",
        "choices=(\"grpc\",) if False else (\"zmq\",),"
    )]));
    // Python joins adjacent literals: this offers `grpcweb` alone.
    assert!(!offers_grpc(&[(
        "choices=(\"grpc\",),",
        "choices=(\"grpc\" \"web\",),"
    )]));
    // Undeclared choices prove nothing and fail closed.
    let env = Env::with_lmcache(Engine::Vllm, "0.6.0rc1");
    env.edit(MP_CONFIG, "        choices=(\"grpc\",),\n", "");
    assert!(check_failed(&env).contains("--transport option with choice grpc"));
    // Drift across the lines is refused both ways: the installed connector
    // would not speak the transport rendered for the registered version.
    for engine in [Engine::Vllm, Engine::Sglang] {
        for (installed, registered) in [("0.6.0rc1", "0.5.8"), ("0.5.8", "0.6.0rc1")] {
            let env = Env::with_lmcache(engine, installed);
            let stale = LmcacheRegistration::new(registered, env.register().digest);
            let failure = env.check(Some(&stale)).unwrap_err();
            assert_eq!(failure.reason, LmcacheOffReason::CheckFailed);
            assert!(
                failure.detail.contains("different request transports"),
                "{failure}"
            );
        }
    }
    let env = Env::with_lmcache(Engine::Vllm, "0.6.0rc1");
    // A registered version outside the supported lines names no transport.
    let unknown = LmcacheRegistration::new("0.7.0", env.register().digest);
    let failure = env.check(Some(&unknown)).unwrap_err();
    assert_eq!(failure.reason, LmcacheOffReason::VersionUnsupported);
}

// T45 (ADR 0034 amendment A6, #464): the check does not evaluate code, so an
// `add_argument` that is not a plain statement of its function body (nested
// under a condition, `try`, `with` or a loop, or inside an expression) may
// never run and reads as undeclared, failing closed. The released 0.5.6
// through 0.6.0rc1 declarations still read as offered.
#[test]
fn lmcache_check_refuses_a_transport_declared_under_a_condition() {
    const MP_CONFIG: &str = "lmcache/v1/multiprocess/config.py";
    const DECLARATION: &str =
        "    mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),";
    let offers_grpc = |to: &str| {
        let env = Env::with_lmcache(Engine::Vllm, "0.6.0rc1");
        env.edit(MP_CONFIG, DECLARATION, to);
        env.check_registered().is_ok()
    };
    for guarded in [
        "    if HAS_GRPC:\n        mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),",
        "    if HAS_GRPC: mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),",
        "    try:\n        import grpc\n    except ImportError:\n        pass\n    else:\n        \
         mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),",
        "    for group in (mp_group,):\n        group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),",
        "    with grpc_available():\n        mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),",
        "    HAS_GRPC and mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),",
    ] {
        assert!(!offers_grpc(guarded), "{guarded}");
    }
    // A completed block before the declaration does not guard it, and a
    // line continuation is part of the statement.
    assert!(offers_grpc(
        "    if HAS_GRPC:\n        pass\n    mp_group.add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),"
    ));
    assert!(offers_grpc(
        "    mp_group \\\n        .add_argument(\n        \"--transport\",\n        choices=(\"grpc\",),"
    ));
    // A guarded declaration of another option does not disturb this one.
    assert!(offers_grpc(&format!(
        "    if HAS_GRPC:\n        mp_group.add_argument(\"--grpc-extra\", choices=(\"x\",))\n{DECLARATION}"
    )));
    for engine in [Engine::Vllm, Engine::Sglang] {
        for version in ["0.5.6", "0.5.7", "0.5.8", "0.6.0rc1"] {
            Env::with_lmcache(engine, version)
                .check_registered()
                .unwrap_or_else(|failure| panic!("{version}: {failure}"));
            Env::with_lmcache(engine, version)
                .check_registered_as(TransferMode::EngineDriven)
                .unwrap_or_else(|failure| panic!("{version} engine-driven: {failure}"));
        }
    }
}

// T45 (ADR 0034 / ADR 0018 amendment A7): SGLang 1.0.0 keeps the unified
// LMCache radix cache registry, cache_salt plumbing and non-clearing reset
// (moving Mamba state slot free to `token_to_kv_pool_allocator.state_slots`).
// Mutations to reset still fail closed as `sleep_clears_cache`. CPU fixture
// only; not qualification.
#[test]
fn sglang_100_passes_lmcache_shape_and_sleep_preservation_checks() {
    for lmcache_version in ["0.5.8", "0.6.0rc1"] {
        let env = Env::with_lmcache(Engine::Sglang, lmcache_version);
        copy_tree(&Path::new(FIXTURES).join("sglang-1.0.0"), &env.site);
        let restart = env
            .check_registered_as(TransferMode::LmcacheDriven)
            .expect("SGLang 1.0.0 restart_only");
        assert_eq!(restart.version, lmcache_version);
        let park = env
            .check_registered_as(TransferMode::EngineDriven)
            .expect("SGLang 1.0.0 parking");
        assert_eq!(park.version, lmcache_version);
        env.assert_nothing_ran();
    }

    let env = Env::with_lmcache(Engine::Sglang, "0.5.8");
    copy_tree(&Path::new(FIXTURES).join("sglang-1.0.0"), &env.site);
    env.edit(
        "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py",
        "connector.end_all_sessions()",
        "connector.clear()",
    );
    assert_eq!(
        env.check_registered_as(TransferMode::EngineDriven)
            .unwrap_err()
            .reason,
        LmcacheOffReason::SleepClearsCache,
    );
}
