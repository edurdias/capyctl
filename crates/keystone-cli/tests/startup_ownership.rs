//! SPEC §§13.2, 15.2 / T02 T04 T33 T37: ownership covers preparation,
//! not just coordinator-session construction. CPU coverage, not qualification.

mod support;

use keystone_controller::ownership::CoordinatorStateLock;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use support::process::{free_ports, output_within, Guarded};

// T02 T37 fixture hygiene: a reaped role's numeric group is no longer the
// guard's to signal, even if another child still belongs to that group.
#[test]
fn dropping_a_reaped_role_does_not_signal_its_old_group() {
    use std::os::unix::process::CommandExt;
    let mut leader = Guarded::spawn(Command::new("cat").stdin(Stdio::piped()));
    let group = i32::try_from(leader.id()).unwrap();
    assert!(group > 1);
    let mut peer = Command::new("cat")
        .stdin(Stdio::piped())
        .process_group(group)
        .spawn()
        .unwrap();
    drop(leader.child().stdin.take());
    assert!(leader.child().wait().unwrap().success());
    drop(leader);
    drop(peer.stdin.take());
    assert!(peer.wait().unwrap().success());
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    size: u64,
    mode: u32,
    modified: (i64, i64),
    hash: Option<Vec<u8>>,
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Entry> {
    fn visit(root: &Path, path: &Path, entries: &mut BTreeMap<PathBuf, Entry>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        let hash = metadata
            .is_file()
            .then(|| Sha256::digest(fs::read(path).unwrap()).to_vec());
        entries.insert(
            path.strip_prefix(root).unwrap().to_path_buf(),
            Entry {
                size: metadata.len(),
                mode: metadata.mode(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
                hash,
            },
        );
        if metadata.is_dir() {
            for child in fs::read_dir(path).unwrap() {
                visit(root, &child.unwrap().path(), entries);
            }
        }
    }
    let mut entries = BTreeMap::new();
    visit(root, root, &mut entries);
    entries
}

fn standalone(state: &Path) -> Command {
    let mut command = support::keystone();
    command
        .args(["start", "standalone", "--state-dir"])
        .arg(state);
    let ports = free_ports(2, false);
    command.env("KEYSTONE_INFERENCE_ADDR", format!("127.0.0.1:{}", ports[0]));
    command.env(
        "KEYSTONE_MANAGEMENT_ADDR",
        format!("127.0.0.1:{}", ports[1]),
    );
    command.env("XDG_CONFIG_HOME", state.join("legacy"));
    command
}

fn start(state: &Path) -> Guarded {
    start_command(standalone(state))
}

fn start_command(mut command: Command) -> Guarded {
    command
        .arg("--json")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = Guarded::spawn(&mut command);
    let output = child.child().stdout.take().unwrap();
    let (sent, received) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            let Ok(line) = line else { break };
            if line.contains("\"role\":\"standalone\"") {
                let _ = sent.send(());
            }
        }
    });
    received
        .recv_timeout(Duration::from_secs(10))
        .expect("standalone starts");
    child
}

fn stop(child: &mut Guarded) {
    child.signal(libc::SIGTERM);
    assert!(child
        .exit_within(Duration::from_secs(10), "standalone shutdown")
        .success());
}

fn refuse(command: &mut Command) -> String {
    let output = output_within(command, Duration::from_secs(5));
    assert!(!output.status.success(), "unexpected successful start");
    String::from_utf8(output.stderr).unwrap()
}

fn refuse_owned(command: &mut Command, exit: i32, code: &str) -> String {
    let output = output_within(command.arg("--json"), Duration::from_secs(5));
    let context = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(exit), "{context}");
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).expect(&context);
    assert_eq!(error["code"], code, "{context}");
    error["message"].as_str().expect(&context).to_owned()
}

fn private_file(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

// SPEC §§13.2, 15.2 / T02 T03 T04: a real first CLI start succeeds when
// every state-root parent is absent and the child's umask permits group write.
#[test]
fn first_cli_start_creates_private_missing_parents_under_umask_002() {
    use std::os::unix::process::CommandExt;
    let root = support::safe_state_dir();
    let state = root.path().join("absent/parents/state");
    let mut command = standalone(&state);
    command.env("HOME", root.path());
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o002);
            Ok(())
        });
    }
    let mut child = start_command(command);
    for directory in [
        root.path().join("absent"),
        root.path().join("absent/parents"),
        state.clone(),
        state.join("server"),
        state.join("identity"),
    ] {
        assert_eq!(fs::metadata(directory).unwrap().mode() & 0o777, 0o700);
    }
    assert_eq!(
        fs::metadata(root.path().join("models")).unwrap().mode() & 0o777,
        0o755
    );
    stop(&mut child);
}

fn unsettled_install_charge(state: &Path, host: &str) {
    let db = rusqlite::Connection::open(state.join("server/srv.sqlite3")).unwrap();
    db.execute(
        "INSERT INTO engine_install_charges(
           host_id,operation_id,memory,disk,retained_disk
         ) VALUES (?1,'pending-build',1,1,1)",
        [host],
    )
    .unwrap();
}

// T04 T33 T37 T58: same-binary contention preserves installer state too,
// not evidence for different embedded manifests or old binaries' ordering.
#[test]
fn refused_same_binary_start_preserves_the_prepared_state_tree() {
    let root = support::safe_state_dir();
    let state = root.path().join("state");
    let mut first = start(&state);
    let install_root = support::isolated_home().join(".local/share/keystone/engine-installs");
    for directory in [
        state.join("engine-install-service/previews"),
        install_root.join("retained/output"),
    ] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
            .unwrap();
    }
    private_file(
        &state.join("engine-install-service/previews/retained.json"),
        b"{\"operation_id\":\"pending-build\"}\n",
    );
    private_file(
        &install_root.join("retained/output/kept"),
        b"retained output",
    );
    unsettled_install_charge(&state, "standalone");
    let db = rusqlite::Connection::open(state.join("server/srv.sqlite3")).unwrap();
    db.execute(
        "INSERT INTO engine_install_uninstall_claims(
           host_id,operation_id,directory,digest
         ) VALUES ('standalone','pending-removal',?1,?2)",
        rusqlite::params![
            install_root.join("retained").to_str().unwrap(),
            "a".repeat(64)
        ],
    )
    .unwrap();
    drop(db);
    first.signal(libc::SIGSTOP);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let status = fs::read_to_string(format!("/proc/{}/status", first.id())).unwrap();
        if status.contains("\nState:\tT") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the owner stops for a stable snapshot"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // A loser used to repair this helper and migrate both absent registrations.
    private_file(
        &state.join("runtime/keystone_vllm_guard.py"),
        b"# changed helper\n",
    );
    let legacy = state.join("config");
    private_file(
        &legacy.join("engines.yaml"),
        b"schema_version: 1\nkind: engines\nruntime_profiles: {}\n",
    );
    private_file(
        &legacy.join("custom-engines.yaml"),
        b"schema_version: 1\nkind: custom_engines\nruntime_profiles: {}\n",
    );
    let executable = state.join("probe");
    keystone_config::test_support::write_executable(
        &executable,
        format!(
            "#!/bin/sh\nprintf ran > '{}'\nprintf '0.34.0\\n'\n",
            state.join("probe-ran").display()
        ),
        0o700,
    )
    .unwrap();
    let lock = state.join("server/controller.lock");
    let inode = fs::metadata(&lock).unwrap().ino();
    let before = (tree(&state), tree(&install_root));
    let message = refuse_owned(
        standalone(&state)
            .arg("--config")
            .arg(state.join("config/standalone.yaml"))
            .env("KEYSTONE_VLLM_BIN", executable),
        6,
        "controller_owned",
    );
    assert!(
        message.contains("use the existing role or choose a different state directory"),
        "{message}"
    );
    assert_eq!((tree(&state), tree(&install_root)), before);
    assert_eq!(fs::metadata(lock).unwrap().ino(), inode);
    first.signal(libc::SIGCONT);
    stop(&mut first);
}

// T02 T04 T33: losing an empty first-run race creates no defaults or store;
// the lock winner's crash leaves a reusable inode, not a permanent lease.
#[test]
fn fresh_state_refusal_and_pre_store_crash_recover_without_unlinking() {
    const CHILD: &str = "KEYSTONE_TEST_EARLY_OWNER";
    if let Some(directory) = std::env::var_os(CHILD) {
        let _ownership = CoordinatorStateLock::bootstrap(Path::new(&directory)).unwrap();
        std::process::exit(0); // Deliberately skip Rust drops, as a process crash does.
    }
    let root = support::safe_state_dir();
    let state = root.path().join("state");
    let server = state.join("server");
    let ownership = CoordinatorStateLock::bootstrap(&server).unwrap();
    let before = tree(&state);
    assert!(refuse_owned(&mut standalone(&state), 6, "controller_owned")
        .contains("use the existing role or choose a different state directory"));
    assert_eq!(tree(&state), before);
    assert!(!state.join("identity").exists());
    assert!(!server.join("srv.sqlite3").exists());
    let inode = fs::metadata(server.join("controller.lock")).unwrap().ino();
    drop(ownership);
    let output = output_within(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fresh_state_refusal_and_pre_store_crash_recover_without_unlinking",
            ])
            .env(CHILD, &server),
        Duration::from_secs(5),
    );
    assert!(output.status.success(), "{output:?}");
    let mut next = start(&state);
    assert_eq!(
        fs::metadata(server.join("controller.lock")).unwrap().ino(),
        inode
    );
    assert!(state.join("config/standalone.yaml").is_file());
    assert!(state.join("identity/credentials").is_file());
    stop(&mut next);
}

// T02 T04 T33: generation failure before SQLite and runtime failure after
// generation but before session creation both release their ownership guard.
#[test]
fn preparation_errors_release_the_guard_and_preserve_generated_identity_on_retry() {
    let root = support::safe_state_dir();
    let state = root.path().join("state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let obstruction = state.join("identity");
    private_file(&obstruction, b"not a directory");
    refuse(&mut standalone(&state));
    assert!(!state.join("server/srv.sqlite3").exists());
    assert!(CoordinatorStateLock::bootstrap(&state.join("server")).is_ok());
    fs::remove_file(obstruction).unwrap();
    let message = refuse(
        standalone(&state)
            .arg("--runtime-dir")
            .arg(state.join("missing-runtime")),
    );
    assert!(message.contains("keystone_vllm_guard.py"), "{message}");
    let credentials = fs::read(state.join("identity/credentials")).unwrap();
    let document = fs::read(state.join("config/standalone.yaml")).unwrap();
    let db = rusqlite::Connection::open(state.join("server/srv.sqlite3")).unwrap();
    assert_eq!(
        db.query_row("SELECT epoch FROM coordinator_session", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    drop(db);
    let mut next = start(&state);
    assert_eq!(
        fs::read(state.join("identity/credentials")).unwrap(),
        credentials
    );
    assert_eq!(
        fs::read(state.join("config/standalone.yaml")).unwrap(),
        document
    );
    stop(&mut next);
    let db = rusqlite::Connection::open(state.join("server/srv.sqlite3")).unwrap();
    assert_eq!(
        db.query_row("SELECT epoch FROM coordinator_session", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

// T04 T33 T58: pending released and installer migrations are not applied by a
// refused start. The next owner applies the unchanged sequence exactly once.
#[test]
fn pending_migration_waits_for_controller_ownership() {
    let root = support::safe_state_dir();
    let state = root.path().join("state");
    keystone_config::generate_default(keystone_config::ConfigKind::Standalone, &state).unwrap();
    let path = state.join("server/srv.sqlite3");
    drop(keystone_store::Store::open(&path).unwrap());
    let db = rusqlite::Connection::open(&path).unwrap();
    // Restore the released v65 shape, including the v41 data-step owner
    // constraints, before removing stamps; SQL-only prefixes omit data steps.
    db.execute_batch(include_str!(
        "../../keystone-store/tests/fixtures/without-installer-v67.sql"
    ))
    .unwrap();
    let stamp = 65;
    db.execute_batch("DROP TABLE raw_host_publications;")
        .unwrap();
    db.execute("DELETE FROM schema_migrations WHERE version > ?1", [stamp])
        .unwrap();
    drop(db);
    let owner = CoordinatorStateLock::bootstrap(&state.join("server")).unwrap();
    let before = tree(&state);
    assert!(refuse_owned(&mut standalone(&state), 6, "controller_owned")
        .contains("use the existing role or choose a different state directory"));
    assert_eq!(tree(&state), before);
    drop(owner);
    let mut next = start(&state);
    stop(&mut next);
    let db = rusqlite::Connection::open(path).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM schema_migrations WHERE version > ?1",
            [stamp],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        keystone_store::migrations::latest_version() - stamp
    );
    assert_eq!(db.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='raw_host_publications'", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(db.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='engine_install_charges'", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
}

// T02 T04: the 0.1.12 config-home registration layout upgrades once;
// both originals and their revision headers remain byte-for-byte unchanged.
#[test]
fn legacy_registration_pair_is_copied_only_by_the_owner() {
    let root = support::safe_state_dir();
    let state = root.path().join("state");
    let legacy = state.join("legacy/keystone");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&legacy)
        .unwrap();
    let built_in =
        b"# keystone-document-revision: 7\nschema_version: 1\nkind: engines\nruntime_profiles: {}\n";
    let custom = b"# keystone-document-revision: 9\nschema_version: 1\nkind: custom_engines\nruntime_profiles: {}\n";
    private_file(&legacy.join("engines.yaml"), built_in);
    private_file(&legacy.join("custom-engines.yaml"), custom);
    keystone_config::defaults::create_standalone_credentials(&state).unwrap();
    let credentials = fs::read(state.join("identity/credentials")).unwrap();
    // SPEC §15.2 / T02 T04: load the released document, not today's defaults.
    let document = include_str!("fixtures/standalone-v0.1.12.yaml")
        .replace("${STATE_DIR}", state.to_str().unwrap())
        .into_bytes();
    let config = state.join("config");
    fs::create_dir(&config).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
    private_file(&config.join("standalone.yaml"), &document);
    // SPEC §13.2 / T04 T33: this released stamp-58 fixture includes the
    // Rust-side schema changes as well as the historical migration SQL.
    let server = state.join("server");
    fs::create_dir(&server).unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o700)).unwrap();
    let database = server.join("srv.sqlite3");
    let db = rusqlite::Connection::open(&database).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    db.execute_batch(include_str!("fixtures/store-v0.1.12.sql"))
        .unwrap();
    drop(db);
    fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
    let ownership = CoordinatorStateLock::bootstrap(&state.join("server")).unwrap();
    let before = tree(&state);
    refuse(&mut standalone(&state));
    assert_eq!(tree(&state), before);
    drop(ownership);
    for _ in 0..2 {
        let mut next = start(&state);
        stop(&mut next);
        for (name, expected) in [
            ("engines.yaml", built_in.as_slice()),
            ("custom-engines.yaml", custom.as_slice()),
        ] {
            assert_eq!(fs::read(state.join(name)).unwrap(), expected);
            assert_eq!(fs::read(legacy.join(name)).unwrap(), expected);
        }
        let db = rusqlite::Connection::open(&database).unwrap();
        assert_eq!(
            db.query_row("SELECT MAX(version) FROM schema_migrations", [], |row| row
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            keystone_store::migrations::latest_version()
        );
        assert_eq!(
            fs::read(state.join("identity/credentials")).unwrap(),
            credentials
        );
        assert_eq!(
            fs::read(state.join("config/standalone.yaml")).unwrap(),
            document
        );
    }
}

// T04 T37: server defaults and discovery records are behind controller.lock;
// hosts retain their existing identity.lock instead of adding a new lock.
#[test]
fn server_and_host_refuse_before_their_preparation_writes() {
    let root = support::safe_state_dir();
    let server = root.path().join("server");
    let owner = CoordinatorStateLock::bootstrap(&server).unwrap();
    let before = tree(&server);
    let message = refuse_owned(
        support::keystone()
            .args(["start", "server", "--state-dir"])
            .arg(&server),
        2,
        "invalid_config",
    );
    assert!(message.starts_with("Server identity refused:"), "{message}");
    assert!(
        message.contains("is in use by another keystone process"),
        "{message}"
    );
    assert_eq!(tree(&server), before);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(server.join("identity"))
        .unwrap();
    let before = tree(&server);
    let message = refuse_owned(
        support::keystone()
            .args(["start", "server", "--state-dir"])
            .arg(&server),
        2,
        "invalid_config",
    );
    assert!(message.starts_with("Server identity refused:"), "{message}");
    assert_eq!(tree(&server), before);
    drop(owner);
    let host = root.path().join("host");
    let output = output_within(
        support::keystone()
            .args(["init", "host", "--state-dir"])
            .arg(&host),
        Duration::from_secs(10),
    );
    assert!(output.status.success(), "{output:?}");
    let identity =
        keystone_agent::identity_storage::IdentityDirectory::open(&host.join("identity")).unwrap();
    let before = tree(&host);
    let message = refuse_owned(
        support::keystone()
            .args(["start", "host", "--state-dir"])
            .arg(&host),
        2,
        "invalid_config",
    );
    assert!(message.contains("Host identity"), "{message}");
    assert_eq!(tree(&host), before);
    fs::remove_file(host.join("config/host.yaml")).unwrap();
    let before = tree(&host);
    let message = refuse_owned(
        support::keystone()
            .args(["start", "host", "--state-dir"])
            .arg(&host),
        2,
        "invalid_config",
    );
    assert!(message.contains("identity"), "{message}");
    assert_eq!(tree(&host), before);
    drop(identity);
}

// T03 T37: implicit host initialization validates the existing ancestor chain
// before even the minimal directories needed to hold identity.lock are made.
#[test]
fn host_first_run_refuses_unsafe_ancestors_before_bootstrap() {
    let root = support::safe_state_dir();
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o770)).unwrap();
    let before = tree(root.path());
    let message = refuse(
        support::keystone()
            .args(["start", "host", "--state-dir"])
            .arg(shared.join("absent")),
    );
    assert!(
        message.contains("writable by group or other users"),
        "{message}"
    );
    assert_eq!(tree(root.path()), before);
}

// T04 T33 T58: inspection tasks join, while a deliberate observer retains ownership.
#[tokio::test]
async fn standalone_observer_retains_ownership_after_the_role_shuts_down() {
    let root = support::safe_state_dir();
    let ports = support::engine_ports();
    let app = support::try_boot_on(root.path(), ports).await.unwrap();
    let host = app.host_document()["name"].as_str().unwrap().to_owned();
    app.shutdown().await.unwrap();
    unsettled_install_charge(root.path(), &host);
    let app = support::try_boot_on(root.path(), ports).await.unwrap();
    let observer = app.store.clone();
    app.shutdown().await.unwrap();
    let server = root.path().join("server");
    assert!(CoordinatorStateLock::bootstrap(&server).is_err());
    assert_eq!(observer.deployment_count().unwrap(), 0);
    drop(observer);
    assert!(CoordinatorStateLock::bootstrap(&server).is_ok());
    let db = rusqlite::Connection::open(server.join("srv.sqlite3")).unwrap();
    assert!(
        !db.query_row(
            "SELECT verified_end FROM engine_install_charges WHERE operation_id='pending-build'",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap(),
        "shutdown must not invent worker-exit evidence"
    );
}

// T02 T04 T37: two synchronized processes race the genuinely absent lock
// directory chain; only one owns it and both reuse the same persistent inode.
#[test]
fn concurrent_first_bootstrap_has_one_owner_and_recovers_after_exit() {
    const CHILD: &str = "KEYSTONE_TEST_CONCURRENT_BOOTSTRAP";
    if let Some(directory) = std::env::var_os(CHILD) {
        println!("EARLY_READY");
        std::io::stdout().flush().unwrap();
        std::io::stdin().read_exact(&mut [0]).unwrap();
        match CoordinatorStateLock::bootstrap(Path::new(&directory)) {
            Ok(guard) => {
                println!("EARLY_OWNED");
                std::io::stdout().flush().unwrap();
                std::io::stdin().read_exact(&mut [0]).unwrap();
                drop(guard);
            }
            Err(keystone_controller::OwnedStateError::Ownership(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{error}");
                println!("EARLY_REFUSED");
            }
            Err(error) => panic!("unexpected bootstrap refusal: {error}"),
        }
        std::io::stdout().flush().unwrap();
        std::process::exit(0);
    }
    let root = support::safe_state_dir();
    let state = root.path().join("absent");
    let server = state.join("server");
    let (sent, received) = mpsc::channel();
    let mut children = Vec::new();
    for index in 0..2 {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "concurrent_first_bootstrap_has_one_owner_and_recovers_after_exit",
                "--nocapture",
            ])
            .env(CHILD, &server)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = Guarded::spawn(&mut command);
        let output = child.child().stdout.take().unwrap();
        let sent = sent.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Some(marker) = ["EARLY_READY", "EARLY_OWNED", "EARLY_REFUSED"]
                    .into_iter()
                    .find(|marker| line.contains(*marker))
                {
                    let _ = sent.send((index, marker));
                }
            }
        });
        children.push(child);
    }
    for _ in 0..2 {
        assert_eq!(
            received.recv_timeout(Duration::from_secs(5)).unwrap().1,
            "EARLY_READY"
        );
    }
    assert!(!state.exists());
    for child in &mut children {
        child
            .child()
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"g")
            .unwrap();
    }
    let mut winner = None;
    let mut refused = 0;
    for _ in 0..2 {
        let (index, result) = received.recv_timeout(Duration::from_secs(5)).unwrap();
        match result {
            "EARLY_OWNED" => assert!(winner.replace(index).is_none()),
            "EARLY_REFUSED" => refused += 1,
            _ => panic!("unexpected child result: {result}"),
        }
    }
    assert_eq!(refused, 1);
    for directory in [&state, &server] {
        assert_eq!(fs::metadata(directory).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    }
    let inode = fs::metadata(server.join("controller.lock")).unwrap().ino();
    children[winner.unwrap()]
        .child()
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"x")
        .unwrap();
    for child in &mut children {
        assert!(child
            .exit_within(Duration::from_secs(5), "bootstrap exit")
            .success());
    }
    let _next = CoordinatorStateLock::bootstrap(&server).unwrap();
    assert_eq!(
        fs::metadata(server.join("controller.lock")).unwrap().ino(),
        inode
    );
}

// SPEC §§13.2,15.2 / T02 T04 T33: acquiring ownership must not remove the
// permission repair and first-open crash recovery of an ordinary 0.2.0 start.
#[test]
fn ordinary_starts_repair_permissions_and_first_open_crash_leaves() {
    let root = support::safe_state_dir();
    for case in ["state-root", "server", "database", "first-open-crash"] {
        let state = root.path().join(case);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state)
            .unwrap();
        let server = state.join("server");
        let database = server.join("srv.sqlite3");
        if case == "state-root" {
            fs::set_permissions(&state, fs::Permissions::from_mode(0o777)).unwrap();
        } else {
            fs::DirBuilder::new().mode(0o700).create(&server).unwrap();
            if case == "server" {
                fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
            } else {
                if case == "database" {
                    let mut previous = start(&state);
                    stop(&mut previous);
                    assert!(database.is_file());
                    assert!(state.join("config/standalone.yaml").is_file());
                }
                for name in ["srv.sqlite3", "srv.sqlite3-wal", "srv.sqlite3-shm"] {
                    let path = server.join(name);
                    if !path.exists() {
                        fs::write(&path, []).unwrap();
                    }
                    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
                }
            }
        }
        let mut running = start(&state);
        assert_eq!(
            fs::metadata(&state).unwrap().mode() & 0o777,
            0o700,
            "{case}"
        );
        assert_eq!(
            fs::metadata(&server).unwrap().mode() & 0o777,
            0o700,
            "{case}"
        );
        for name in ["srv.sqlite3", "srv.sqlite3-wal", "srv.sqlite3-shm"] {
            assert_eq!(
                fs::metadata(server.join(name)).unwrap().mode() & 0o777,
                0o600,
                "{case}: {name}"
            );
        }
        stop(&mut running);
    }
}

// Issue #407 / SPEC §13.2: starting a second standalone role on an already-owned
// state directory returns a named ownership-conflict refusal (`controller_owned`,
// exit 6) in both text and JSON with an actionable hint, without disturbing the
// running role or mutating its state. Unsafe state paths remain `invalid_config`
// (exit 2).
#[test]
fn second_standalone_start_on_owned_state_reports_controller_owned_in_text_and_json() {
    let root = support::safe_state_dir();
    let state = root.path().join("state");
    let mut first = start(&state);

    let lock = state.join("server/controller.lock");
    let inode = fs::metadata(&lock).unwrap().ino();

    // Text mode
    let text_out = output_within(
        standalone(&state).args(["--format", "text"]),
        Duration::from_secs(5),
    );
    let text_stderr = String::from_utf8(text_out.stderr).unwrap();
    assert_eq!(text_out.status.code(), Some(6), "{text_stderr}");
    assert!(
        text_stderr.contains("error [controller_owned]:"),
        "{text_stderr}"
    );
    assert!(
        text_stderr.contains("use the existing role or choose a different state directory"),
        "{text_stderr}"
    );

    // JSON mode
    let json_message = refuse_owned(&mut standalone(&state), 6, "controller_owned");
    assert!(
        json_message.contains("use the existing role or choose a different state directory"),
        "{json_message}"
    );

    // Running role is still alive and owns the same lock inode.
    assert!(
        first.child().try_wait().unwrap().is_none(),
        "running standalone role should not exit on conflicting start"
    );
    assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);

    stop(&mut first);

    // Separately, an unsafe state path still reports invalid_config (exit 2).
    let unsafe_root = root.path().join("unsafe-parent");
    fs::create_dir(&unsafe_root).unwrap();
    fs::set_permissions(&unsafe_root, fs::Permissions::from_mode(0o770)).unwrap();
    let unsafe_state = unsafe_root.join("state");
    let unsafe_msg = refuse_owned(&mut standalone(&unsafe_state), 2, "invalid_config");
    assert!(unsafe_msg.contains("unsafe"), "{unsafe_msg}");
}
