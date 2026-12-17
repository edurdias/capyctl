//! Issue #360 / T01 T03 T04 T33 T37: subprocess inspection must leave the
//! complete state tree and its private parent unchanged, including sidecars.
//!
//! KEYSTONE_PREFLIGHT_TEST_ROOT selects scratch on ext4/XFS/Btrfs/tmpfs/ramfs/F2FS,
//! with no symlink or group/other-writable ancestors (for example /home/me).
//! Missing usable supported scratch fails by default. Set
//! KEYSTONE_PREFLIGHT_ALLOW_MISSING_TEST_ROOT=1 only to explicitly skip those
//! cases on unsuitable hosts. Unsupported-filesystem and capability probes
//! remain optional. scripts/ci-local.sh supplies fresh protected scratch.
mod support;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, SystemTime};

use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use support::protected_scratch::{
    filesystem_magic, protected_fixture, protected_fixture_in, require_supported_fixture,
};

macro_rules! fixture {
    () => {
        match protected_fixture(true) {
            Some(directory) => directory,
            None => {
                eprintln!("SKIP: no protected supported test scratch (KEYSTONE_PREFLIGHT_ALLOW_MISSING_TEST_ROOT=1)");
                return;
            }
        }
    };
}
#[path = "preflight/configuration.rs"]
mod configuration_cases;

#[test]
#[should_panic(expected = "no protected supported test scratch")]
fn missing_supported_fixture_fails_by_default() {
    let directory = protected_fixture_in(true, []);
    require_supported_fixture(directory, true, false);
}

#[test]
fn missing_supported_fixture_allows_explicit_opt_out() {
    let directory = protected_fixture_in(true, []);
    assert!(require_supported_fixture(directory, true, true).is_none());
}

#[test]
fn missing_unsupported_filesystem_probe_remains_optional() {
    let directory = protected_fixture_in(false, []);
    assert!(require_supported_fixture(directory, false, false).is_none());
}
fn mkdir(path: &Path) {
    let mut missing = Vec::new();
    let mut ancestor = path;
    while !ancestor.exists() {
        missing.push(ancestor);
        ancestor = ancestor
            .parent()
            .expect("fixture path has an existing ancestor");
    }
    for directory in missing.into_iter().rev() {
        fs::create_dir(directory).unwrap();
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
fn file(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}
fn age_access(path: &Path) {
    fs::File::open(path)
        .unwrap()
        .set_times(
            fs::FileTimes::new().set_accessed(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
        )
        .unwrap();
}
fn database(path: &Path, stamp: i64, lineage: bool) {
    mkdir(path.parent().unwrap());
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY);")
        .unwrap();
    connection
        .execute("INSERT INTO schema_migrations VALUES(?1)", [stamp])
        .unwrap();
    if lineage {
        connection
            .execute_batch("CREATE TABLE ui_sessions(id); CREATE TABLE ui_signin_links(id);")
            .unwrap();
        if (68..=keystone_store::migrations::latest_version()).contains(&stamp) {
            connection
                .execute_batch(keystone_store::migrations::MIGRATIONS[67])
                .unwrap();
        }
        if (69..=keystone_store::migrations::latest_version()).contains(&stamp) {
            connection
                .execute_batch(keystone_store::migrations::MIGRATIONS[68])
                .unwrap();
        }
    }
    drop(connection);
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    inode: u64,
    dev: u64,
    size: u64,
    mtime: (i64, i64),
    atime: (i64, i64),
    ctime: (i64, i64),
    hash: Vec<u8>,
}

// The assertion itself must not contaminate the access times it measures.
fn directory_names(path: &Path) -> Vec<PathBuf> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOATIME)
        .open(path)
        .unwrap();
    let mut directory = nix::dir::Dir::from(file).unwrap();
    let mut names = Vec::new();
    for entry in directory.iter() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_bytes();
        if matches!(name, b"." | b"..") {
            continue;
        }
        use std::os::unix::ffi::OsStrExt;
        names.push(path.join(std::ffi::OsStr::from_bytes(name)));
    }
    names.sort();
    names
}
fn tree(path: &Path) -> BTreeMap<PathBuf, Entry> {
    fn visit(path: &Path, result: &mut BTreeMap<PathBuf, Entry>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        let mut hash = Vec::new();
        if metadata.is_file() {
            let mut bytes = Vec::new();
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOATIME | libc::O_NOFOLLOW)
                .open(path)
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            hash = Sha256::digest(bytes).to_vec();
        }
        if metadata.is_dir() {
            for child in directory_names(path) {
                visit(&child, result);
            }
        }
        result.insert(
            path.to_path_buf(),
            Entry {
                mode: metadata.mode(),
                uid: metadata.uid(),
                gid: metadata.gid(),
                links: metadata.nlink(),
                inode: metadata.ino(),
                dev: metadata.dev(),
                size: metadata.len(),
                mtime: (metadata.mtime(), metadata.mtime_nsec()),
                atime: (metadata.atime(), metadata.atime_nsec()),
                ctime: (metadata.ctime(), metadata.ctime_nsec()),
                hash,
            },
        );
    }
    let mut result = BTreeMap::new();
    visit(path, &mut result);
    result
}
fn command(root: &Path, parent: &Path, extra: &[&str]) -> Output {
    support::keystone()
        .args(["preflight", "--role", "standalone", "--state-dir"])
        .arg(root)
        .arg("--format")
        .arg("json")
        .args(extra)
        .env("HOME", parent)
        .env("XDG_CONFIG_HOME", parent.join("legacy"))
        .env("TMPDIR", parent.join("must-not-create-temp"))
        .output()
        .unwrap()
}
fn checked(parent: &Path, root: &Path, extra: &[&str]) -> (Value, i32) {
    let before = tree(parent);
    let output = command(root, parent, extra);
    assert_eq!(
        tree(parent),
        before,
        "preflight changed the tree or its parent"
    );
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stdout)));
    assert_eq!(value["access"]["atime_preserved"], true, "{value}");
    (value, output.status.code().unwrap())
}
fn code(value: &Value, code: &str) -> bool {
    value["refusals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["code"] == code)
}

fn assert_not_quiescent(value: &Value, status: i32) {
    assert_eq!(status, 6, "{value}");
    assert_eq!(value["store"]["stamp"], Value::Null);
    assert_eq!(value["store"]["compatibility"], "unknown");
    assert_eq!(value["verdict"], "retry");
    assert!(code(value, "controller_owned"), "{value}");
}
fn assert_requires_recovery(value: &Value, status: i32) {
    assert_eq!(status, 28, "{value}");
    assert_eq!(value["verdict"], "unavailable");
    assert_eq!(value["code"], "preflight_unavailable", "{value}");
    assert_eq!(value["store"]["stamp"], Value::Null);
    assert_eq!(value["store"]["compatibility"], "unknown");
    if complete_visibility() {
        assert!(code(value, "inspection_requires_recovery"), "{value}");
    } else {
        assert!(
            code(value, "ownership_visibility_restricted") || code(value, "ownership_unavailable"),
            "{value}"
        );
    }
}
fn complete_visibility() -> bool {
    let initial = fs::metadata("/proc/self/ns/pid")
        .is_ok_and(|metadata| metadata.ino() == 0xEFFF_FFFC)
        && fs::metadata("/proc/self/ns/user").is_ok_and(|metadata| metadata.ino() == 0xEFFF_FFFD);
    let Ok(status_text) = fs::read_to_string("/proc/self/status") else {
        return false;
    };
    let depth = status_text
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .map(|line| line.split_whitespace().count());
    initial && depth == Some(1) && fs::read_to_string("/proc/locks").is_ok()
}

// Establish the environment independently, never accept a production
// "unknown" as an excuse to skip definite assertions on an observable host.
fn inspection_visible(value: &Value, status: i32) -> bool {
    if complete_visibility() {
        assert_eq!(value["ownership"]["state"], "observed_unheld");
        true
    } else {
        assert_eq!(value["ownership"]["state"], "unknown");
        assert_eq!(value["store"]["stamp"], Value::Null);
        assert_eq!(value["store"]["compatibility"], "unknown");
        assert_eq!(status, 28);
        assert_eq!(value["code"], "preflight_unavailable", "{value}");
        assert!(
            code(value, "ownership_visibility_restricted") || code(value, "ownership_unavailable")
        );
        false
    }
}

fn determinate_exit(value: &Value, status: i32) {
    if inspection_visible(value, status) {
        assert_eq!(status, 0);
        assert_eq!(value["code"], Value::Null, "{value}");
    }
}

// T01 T03 T37: missing state is not an existing stamp-zero schema.
#[test]
fn absent_empty_and_existing_empty_database_leave_parent_and_tree_unchanged() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let (value, status) = checked(parent.path(), &root, &[]);
    if !inspection_visible(&value, status) {
        return;
    }
    assert_eq!(value["store"]["exists"], false);
    assert_eq!(value["store"]["stamp"], Value::Null);
    assert_eq!(value["store"]["compatibility"], "new");
    assert!(!value["path"]["would_need_creation"]
        .as_array()
        .unwrap()
        .is_empty());
    determinate_exit(&value, status);
    mkdir(&root.join("server"));
    let (value, status) = checked(parent.path(), &root, &[]);
    assert_eq!(value["store"]["compatibility"], "new");
    determinate_exit(&value, status);
    file(&root.join("server/srv.sqlite3"), b"");
    let (value, status) = checked(parent.path(), &root, &[]);
    assert_eq!(value["store"]["exists"], true);
    assert_eq!(value["store"]["stamp"], 0);
    assert_eq!(
        value["store"]["pending_migrations"],
        keystone_store::migrations::latest_version()
    );
    assert_eq!(value["store"]["compatibility"], "upgrade_needed");
    determinate_exit(&value, status);
}

// T33 T37: closed WAL-mode images cover the normal stopped-role store shape.
#[test]
fn current_older_newer_and_prerelease_lineage_are_non_writing() {
    let current = keystone_store::migrations::latest_version();
    for (stamp, lineage, compatibility, expected_exit) in [
        // T33 T37 T58: installer v67 uses the shared released-lineage rule.
        (current, true, "compatible", 0),
        (68, true, "upgrade_needed", 0),
        (66, true, "upgrade_needed", 0),
        (58, false, "upgrade_needed", 0),
        (current + 1, true, "refused", 5),
        (59, false, "refused", 5),
        (current, false, "refused", 5),
    ] {
        let parent = fixture!();
        let root = parent.path().join("state");
        let path = root.join("server/srv.sqlite3");
        database(&path, stamp, lineage);
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA journal_mode=WAL;")
            .unwrap();
        let mut header = [0; 20];
        fs::File::open(&path)
            .unwrap()
            .read_exact(&mut header)
            .unwrap();
        assert_eq!(&header[18..20], &[2, 2]);
        assert!(!root.join("server/srv.sqlite3-wal").exists());
        assert!(!root.join("server/srv.sqlite3-shm").exists());
        mkdir(&root.join("config"));
        file(
            &root.join("config/standalone.yaml"),
            keystone_config::defaults::render_standalone(&root),
        );
        fs::set_permissions(root.join("server"), fs::Permissions::from_mode(0o775)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        age_access(&path);
        age_access(parent.path());
        let (value, status) = checked(parent.path(), &root, &[]);
        if !inspection_visible(&value, status) {
            continue;
        }
        assert_eq!(value["store"]["stamp"], stamp, "{value}");
        assert_eq!(value["store"]["compatibility"], compatibility, "{value}");
        assert_eq!(value["binary"]["store_max"], current);
        assert!(value["path"]["would_repair_permissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|repair| repair["current_mode"] == "0644" && repair["required_mode"] == "0600"));
        assert!(value["path"]["would_repair_permissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|repair| repair["current_mode"] == "0775" && repair["required_mode"] == "0700"));
        if expected_exit == 0 {
            determinate_exit(&value, status);
        } else {
            assert_eq!(status, expected_exit);
            assert!(code(&value, "store_from_newer_version"));
            let detail = value["refusals"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["code"] == "store_from_newer_version")
                .unwrap()["detail"]
                .as_str()
                .unwrap();
            assert!(detail.contains(if stamp > current {
                "newer than"
            } else {
                "lacks the released v59"
            }));
        }
        if compatibility == "upgrade_needed" {
            assert_eq!(value["store"]["pending_migrations"], current - stamp);
            assert!(value["checks"].as_array().unwrap().iter().any(|check| {
                check["code"] == "store_upgrade_needed"
                    && check["detail"]
                        .as_str()
                        .unwrap()
                        .contains(&format!("would migrate from {stamp} to {current}"))
            }));
        }
    }
}

// T61: inspect the same grant schema as startup without reading or changing grants.
#[test]
fn incompatible_desktop_stores_report_the_startup_refusal_without_writing() {
    for (stamp, edit) in [
        (67, "CREATE TABLE desktop_grants(id)"),
        (68, "DROP TABLE desktop_grants"),
        (68, "ALTER TABLE desktop_grants ADD COLUMN preview TEXT"),
        (68, "CREATE TABLE inference_keys(id)"),
        (69, "DROP TABLE inference_default_import"),
        (69, "DROP INDEX inference_keys_active"),
        (69, "ALTER TABLE inference_keys ADD COLUMN secret TEXT"),
    ] {
        let parent = fixture!();
        let root = parent.path().join("state");
        let path = root.join("server/srv.sqlite3");
        database(&path, stamp, true);
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(edit).unwrap();
        let refusal = keystone_store::migrations::apply(&connection).unwrap_err();
        drop(connection);
        let (value, status) = checked(parent.path(), &root, &[]);
        if !inspection_visible(&value, status) {
            continue;
        }
        assert_eq!(status, 5, "{value}");
        assert_eq!(value["store"]["lineage"], "incompatible");
        assert_eq!(value["store"]["compatibility"], "refused");
        assert!(
            value["refusals"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["code"] == "store_from_newer_version"
                    && r["detail"] == refusal.to_string()),
            "{value}"
        );
        if stamp == 67 {
            assert!(refusal.to_string().contains("no upgrade path"));
        }
    }
}

// T03 T37: the command uses the exact startup validators and never repairs.
#[test]
fn unsafe_ancestors_leaves_links_and_normalization_are_refused_without_repair() {
    let parent = fixture!();
    let root = parent.path().join("state");
    database(
        &root.join("server/srv.sqlite3"),
        keystone_store::migrations::latest_version() + 1,
        true,
    );
    mkdir(&root.join("config"));
    file(
        &root.join("config/standalone.yaml"),
        keystone_config::defaults::render_standalone(&root),
    );
    fs::set_permissions(&root, fs::Permissions::from_mode(0o770)).unwrap();
    let (value, status) = checked(parent.path(), &root, &[]);
    if !complete_visibility() {
        assert_eq!(status, 2);
        assert_eq!(value["path"]["safe"], false);
        assert_eq!(value["store"]["compatibility"], "unknown");
        return;
    }
    assert_eq!(
        status, 2,
        "startup validates the path before store compatibility"
    );
    assert_eq!(value["path"]["safe"], false);
    assert!(code(&value, "invalid_config"));
    assert!(!code(&value, "store_from_newer_version"));
    let detail = value["refusals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["code"] == "invalid_config")
        .unwrap()["detail"]
        .as_str()
        .unwrap();
    assert!(detail.contains("writable by group or other users (mode 770)"));
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        root.join("server/srv.sqlite3"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    let (value, status) = checked(parent.path(), &root, &[]);
    assert_eq!(status, 5);
    assert!(!code(&value, "invalid_config"));
    assert!(value["path"]["would_repair_permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|repair| repair["current_mode"] == "0640"));
    fs::set_permissions(
        root.join("server/srv.sqlite3"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::hard_link(root.join("server/srv.sqlite3"), root.join("alias")).unwrap();
    let (value, _) = checked(parent.path(), &root, &[]);
    assert!(code(&value, "invalid_config"));
    fs::remove_file(root.join("alias")).unwrap();
    std::os::unix::fs::symlink(&root, parent.path().join("linked-state")).unwrap();
    let (value, status) = checked(parent.path(), &parent.path().join("linked-state"), &[]);
    assert_eq!(status, 2);
    assert_eq!(value["store"]["compatibility"], "unknown");
    let (value, status) = checked(parent.path(), &root.join(".."), &[]);
    assert_eq!(status, 2);
    assert!(code(&value, "invalid_config"));
    let not_directory = parent.path().join("regular-file");
    file(&not_directory, b"not a directory");
    let (value, status) = checked(parent.path(), &not_directory, &[]);
    assert_eq!(status, 2);
    assert_eq!(value["path"]["safe"], false);
    assert!(code(&value, "invalid_config"));
}

// T04 T33: an existing unlocked file is not evidence of a live owner, and
// preflight must observe a real kernel lock without taking or releasing it.
#[test]
fn held_and_unheld_kernel_locks_do_not_change_files() {
    let parent = fixture!();
    let root = parent.path().join("state");
    mkdir(&root.join("server"));
    drop(keystone_store::Store::open(&root.join("server/srv.sqlite3")).unwrap());
    age_access(&root.join("server/srv.sqlite3"));
    age_access(parent.path());
    let path = root.join("server/controller.lock");
    file(&path, b"retained lock contents");
    let mut holder = spawn_writer(&path, "controller");
    let mut lines = std::io::BufReader::new(holder.0.stdout.take().unwrap());
    loop {
        use std::io::BufRead;
        let mut line = String::new();
        assert_ne!(lines.read_line(&mut line).unwrap(), 0);
        if line.contains("controller-ready") {
            break;
        }
    }
    let (value, status) = checked(parent.path(), &root, &[]);
    if !complete_visibility() || filesystem_magic(&path) == 0x9123_683e {
        // T04 T33: the kernel tuple cannot identify a Btrfs subvolume;
        // ambiguous evidence must not be fabricated into either state.
        assert_eq!(status, 28, "{value}");
        assert_eq!(value["ownership"]["state"], "unknown");
        assert_eq!(value["store"]["stamp"], Value::Null);
        assert!(
            code(&value, "ownership_unavailable")
                || code(&value, "ownership_visibility_restricted")
        );
    } else {
        assert_not_quiescent(&value, status);
        assert_eq!(value["ownership"]["state"], "held");
        assert_eq!(value["ownership"]["pid"], holder.0.id());
        assert!(code(&value, "controller_owned"));
    }
    assert!(holder.0.try_wait().unwrap().is_none());
    holder.release();
    let (value, status) = checked(parent.path(), &root, &[]);
    if !inspection_visible(&value, status) {
        return;
    }
    assert_eq!(
        value["store"]["stamp"],
        keystone_store::migrations::latest_version()
    );
    assert_ne!(value["ownership"]["state"], "held");
    determinate_exit(&value, status);
}

// T03 T37: an unsafe ancestor has the same refusal as startup, independently
// of compatibility refusals, and inspection does not repair that ancestor.
#[test]
fn unsafe_ancestor_has_startups_exact_message_and_exit_without_writes() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let store = root.join("server/srv.sqlite3");
    mkdir(store.parent().unwrap());
    drop(keystone_store::Store::open(&store).unwrap());
    fs::set_permissions(parent.path(), fs::Permissions::from_mode(0o770)).unwrap();
    let expected =
        keystone_launchers::validate_controller_lock_path(&root.join("server/controller.lock"))
            .unwrap_err()
            .to_string();
    age_access(&store);
    age_access(parent.path());
    let (value, status) = checked(parent.path(), &root, &[]);
    assert_eq!(status, 2, "{value}");
    assert_eq!(value["path"]["safe"], false);
    assert_eq!(value["store"]["stamp"], Value::Null);
    assert_eq!(value["store"]["compatibility"], "unknown");
    assert!(value["refusals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|refusal| { refusal["code"] == "invalid_config" && refusal["detail"] == expected }));
}

// T03 T37: config is read without generation, probing or access-time changes;
// registration presence/would-copy never creates engines.yaml.lock or copies.
#[test]
fn config_registration_presence_and_text_json_follow_the_offline_contract() {
    let parent = fixture!();
    let root = parent.path().join("state");
    database(&root.join("server/srv.sqlite3"), 58, false);
    let config = parent.path().join("standalone.yaml");
    file(
        &config,
        b"schema_version: 1\nkind: standalone\nname: local\nserver: {name: local}\nhost: {name: local, runtime_profiles: {}}\n",
    );
    file(
        &parent.path().join("engines.yaml"),
        b"not parsed or copied\n",
    );
    file(
        &parent.path().join("custom-engines.yaml"),
        b"not parsed either\n",
    );
    let (value, status) = checked(
        parent.path(),
        &root,
        &["--config", config.to_str().unwrap()],
    );
    determinate_exit(&value, status);
    assert_eq!(value["registrations"][0]["exists"], false);
    assert_eq!(value["registrations"][0]["legacy_exists"], true);
    assert_eq!(value["registrations"][0]["would_copy"], true);
    assert_eq!(value["registrations"][1]["would_copy"], true);
    file(&root.join("engines.yaml"), b"existing state registration\n");
    let (value, _) = checked(
        parent.path(),
        &root,
        &["--config", config.to_str().unwrap()],
    );
    assert_eq!(value["registrations"][0]["would_copy"], false);
    let before = tree(parent.path());
    let text = support::keystone()
        .args(["preflight", "--role", "standalone", "--state-dir"])
        .arg(&root)
        .arg("--config")
        .arg(&config)
        .env("HOME", parent.path())
        .env("XDG_CONFIG_HOME", parent.path().join("legacy"))
        .output()
        .unwrap();
    assert_eq!(tree(parent.path()), before);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.starts_with("State preflight"));
    if complete_visibility() {
        let current = keystone_store::migrations::latest_version();
        assert!(text.contains(&format!(
            "would migrate from 58 to {current} ({} migrations)",
            current - 58
        )));
    }
    assert!(text.contains("not authorization to start models"));
    file(
        &config,
        b"schema_version: 1\nkind: standalone\nname: local\nserver: {name: local}\nhost: {name: local, runtime_profiles: {}}\nunknown: true\n",
    );
    let (value, status) = checked(
        parent.path(),
        &root,
        &["--config", config.to_str().unwrap()],
    );
    assert_eq!(status, 2);
    assert!(code(&value, "invalid_config"));
}

// T33 T37: nonempty WAL must never be ignored, even if its live index could
// be read. Only a stable, checkpointed main image gives a definite answer.
#[test]
fn live_and_crashed_wal_never_return_a_stale_main_file_stamp() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let path = root.join("server/srv.sqlite3");
    database(&path, 58, false);
    let mut writer = spawn_writer(&path, "wal");
    let mut lines = std::io::BufReader::new(writer.0.stdout.as_mut().unwrap());
    loop {
        use std::io::BufRead;
        let mut line = String::new();
        assert_ne!(lines.read_line(&mut line).unwrap(), 0);
        if line.contains("wal-ready") {
            break;
        }
    }
    drop(lines);
    for suffix in ["-wal", "-shm"] {
        fs::set_permissions(
            format!("{}{suffix}", path.display()),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    // All live WAL connections belong to the child: tree hashing must not
    // close an inode whose POSIX locks are owned by the inspecting parent.
    assert!(
        fs::metadata(format!("{}-wal", path.display()))
            .unwrap()
            .len()
            > 0
    );
    assert!(writer.0.try_wait().unwrap().is_none());
    let (value, status) = checked(parent.path(), &root, &[]);
    assert_requires_recovery(&value, status);
    let crashed = parent.path().join("crashed");
    mkdir(&crashed.join("server"));
    let destination = crashed.join("server/srv.sqlite3");
    for suffix in ["", "-wal", "-shm"] {
        fs::copy(
            format!("{}{suffix}", path.display()),
            format!("{}{suffix}", destination.display()),
        )
        .unwrap();
        fs::set_permissions(
            format!("{}{suffix}", destination.display()),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    let (value, status) = checked(parent.path(), &crashed, &[]);
    assert_requires_recovery(&value, status);
    fs::remove_file(format!("{}-shm", destination.display())).unwrap();
    let (value, status) = checked(parent.path(), &crashed, &[]);
    assert_requires_recovery(&value, status);
    assert!(writer.0.try_wait().unwrap().is_none());
    writer.release();
    // A clean close checkpoints the main image; no caller-side copy or
    // special command mode is needed to inspect the now-stopped store.
    let (value, status) = checked(parent.path(), &root, &[]);
    if !inspection_visible(&value, status) {
        return;
    }
    assert_eq!(value["store"]["read_basis"], "immutable_main");
    assert_eq!(
        value["store"]["stamp"],
        keystone_store::migrations::latest_version() + 1
    );
    assert_eq!(status, 5);
}

// T01 T37: server state is direct, unlike standalone's server subdirectory.
#[test]
fn server_current_schema_and_uri_special_characters_keep_the_read_only_boundary() {
    let parent = fixture!();
    let root = parent.path().join("server ? # %");
    let current = keystone_store::migrations::latest_version();
    database(&root.join("srv.sqlite3"), current, true);
    let before = tree(parent.path());
    let output = support::keystone()
        .args(["preflight", "--role", "server", "--state-dir"])
        .arg(&root)
        .arg("--json")
        .env("HOME", parent.path())
        .env("XDG_CONFIG_HOME", parent.path().join("legacy"))
        .output()
        .unwrap();
    assert_eq!(tree(parent.path()), before);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    if !inspection_visible(&value, output.status.code().unwrap()) {
        return;
    }
    assert_eq!(
        value["store"]["path"],
        root.join("srv.sqlite3").to_str().unwrap()
    );
    assert_eq!(value["store"]["stamp"], current);
    assert_eq!(value["store"]["compatibility"], "compatible");
}

// T37: exercise a genuinely read-only mount when this machine permits a
// private mount namespace; permissions alone do not prove this boundary.
#[test]
fn readonly_filesystem_is_inspected_without_writes_when_namespaces_are_allowed() {
    let parent = fixture!();
    let root = parent.path().join("state");
    mkdir(&root.join("server"));
    drop(keystone_store::Store::open(&root.join("server/srv.sqlite3")).unwrap());
    let before = tree(parent.path());
    let mut command = std::process::Command::new("unshare");
    support::isolate(&mut command);
    let output = command.args(["--mount", "sh", "-c",
        "mount --bind \"$1\" \"$1\" 2>/dev/null || exit 77; mount -o remount,bind,ro \"$1\" 2>/dev/null || exit 77; exec \"$2\" preflight --role standalone --state-dir \"$1\" --json",
        "preflight-readonly"]).arg(&root).arg(support::keystone().get_program()).output();
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("read-only mount test unavailable: unshare not installed");
            return;
        }
        Err(error) => panic!("{error}"),
    };
    assert_eq!(tree(parent.path()), before);
    if output.status.code() == Some(77)
        || String::from_utf8_lossy(&output.stderr).contains("Operation not permitted")
    {
        eprintln!("read-only mount test unavailable: private namespace/mount denied");
        return;
    }
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    if !inspection_visible(&value, output.status.code().unwrap()) {
        return;
    }
    assert_eq!(
        value["store"]["stamp"],
        keystone_store::migrations::latest_version(),
        "{value}"
    );
    assert_eq!(value["store"]["compatibility"], "compatible");
}

// T33 T37: Store::open then drop is the ordinary stopped-role WAL shape.
// Both absent and retained zero-byte WAL must be definite, with no sidecars
// created, modified, recovered or checkpointed by inspection.
#[test]
fn cleanly_closed_current_wal_store_is_definite_without_creating_sidecars() {
    let parent = fixture!();
    let root = parent.path().join("state");
    mkdir(&root.join("server"));
    let path = root.join("server/srv.sqlite3");
    drop(keystone_store::Store::open(&path).unwrap());
    assert!(!root.join("server/srv.sqlite3-wal").exists());
    assert!(!root.join("server/srv.sqlite3-shm").exists());
    file(&root.join("server/controller.lock"), b"");
    age_access(&path);
    age_access(parent.path());
    for empty_wal in [false, true] {
        if empty_wal {
            let wal = root.join("server/srv.sqlite3-wal");
            file(&wal, b"");
            age_access(&wal);
        }
        let (value, status) = checked(parent.path(), &root, &[]);
        if !inspection_visible(&value, status) {
            continue;
        }
        assert_eq!(value["store"]["read_basis"], "immutable_main");
        assert_eq!(
            value["store"]["stamp"],
            keystone_store::migrations::latest_version()
        );
        assert_eq!(value["store"]["lineage"], "released");
        assert_eq!(value["store"]["compatibility"], "compatible");
        determinate_exit(&value, status);
    }
}

#[test]
fn first_run_root_repairs_are_predictions_and_trailing_slashes_are_supported() {
    let parent = fixture!();
    let root = parent.path().join("state");
    mkdir(&root);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o770)).unwrap();
    let (value, status) = checked(parent.path(), &root.join(""), &[]);
    determinate_exit(&value, status);
    assert_eq!(value["path"]["safe"], true);
    assert!(value["path"]["would_repair_permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|repair| repair["current_mode"] == "0770" && repair["required_mode"] == "0700"));
    mkdir(&root.join("config"));
    file(
        &root.join("config/standalone.yaml"),
        keystone_config::defaults::render_standalone(&root),
    );
    let (value, status) = checked(parent.path(), &root, &[]);
    assert_eq!(status, 2, "{value}");
    assert!(code(&value, "invalid_config"));
}

// T03 T37: even an unrepresentable/unsafe path must produce the normal JSON
// refusal rather than panic in Path's JSON serialization.
#[test]
fn non_utf8_and_control_character_paths_still_emit_json_without_writes() {
    use std::os::unix::ffi::OsStringExt;
    let parent = fixture!();
    let root = parent
        .path()
        .join(std::ffi::OsString::from_vec(b"state-\xff".to_vec()));
    let (value, status) = checked(parent.path(), &root, &[]);
    assert_eq!(status, 2);
    assert!(code(&value, "invalid_config"));
    let (value, status) = checked(parent.path(), &parent.path().join("state-\n"), &[]);
    assert_eq!(status, 2);
    assert!(code(&value, "invalid_config"));
}

// T01 T03 T37: a config can name an engine without granting preflight
// permission to execute/probe it or materialize runtime helpers.
#[test]
fn configured_engine_executables_are_not_probed() {
    let parent = fixture!();
    let root = parent.path().join("state");
    database(&root.join("server/srv.sqlite3"), 58, false);
    let probe = parent.path().join("engine-probe");
    let marker = parent.path().join("must-not-run");
    file(
        &probe,
        format!(
            "#!/bin/sh\nprintf ran > '{}'\nprintf '0.5.23\\n'\n",
            marker.display()
        ),
    );
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
    let config = parent.path().join("standalone.yaml");
    file(
        &config,
        serde_json::to_vec(&serde_json::json!({
            "schema_version":1,"kind":"standalone","name":"local","server":{"name":"local"},
            "host":{"name":"local","runtime_profiles":{},"local_engine":{"sglang":probe}}
        }))
        .unwrap(),
    );
    let (value, status) = checked(
        parent.path(),
        &root,
        &["--config", config.to_str().unwrap()],
    );
    determinate_exit(&value, status);
    assert!(!marker.exists());
}

fn age_link(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let times = [libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    }; 2];
    assert_eq!(
        unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                name.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        },
        0
    );
}

#[test]
fn aged_intermediate_links_never_change_parent_or_tree_access_times() {
    let parent = fixture!();
    let root = parent.path().join("state");
    database(
        &root.join("server/srv.sqlite3"),
        keystone_store::migrations::latest_version(),
        true,
    );
    let target = parent.path().join("documents");
    mkdir(&target);
    file(
        &target.join("standalone.yaml"),
        b"schema_version: 1\nkind: standalone\nserver: {}\nhost: {}\n",
    );
    file(&target.join("engines.yaml"), b"{}\n");
    file(&target.join("custom-engines.yaml"), b"{}\n");
    let implicit_config = root.join("config");
    std::os::unix::fs::symlink(&target, &implicit_config).unwrap();
    age_link(&implicit_config);
    let (_, status) = checked(parent.path(), &root, &[]);
    assert_eq!(status, 28);
    fs::remove_file(&implicit_config).unwrap();
    let link = parent.path().join("linked");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    age_link(&link);
    let (value, status) = checked(
        parent.path(),
        &root,
        &["--config", link.join("standalone.yaml").to_str().unwrap()],
    );
    assert_eq!(status, 28);
    assert!(code(&value, "inspection_document_link"));
    let state_link = parent.path().join("linked-state");
    std::os::unix::fs::symlink(&root, &state_link).unwrap();
    age_link(&state_link);
    let (value, status) = checked(parent.path(), &state_link, &[]);
    assert_eq!(status, 2);
    assert_eq!(value["store"]["stamp"], Value::Null);
    let nested = root.join("linked-server");
    std::os::unix::fs::symlink(root.join("server"), &nested).unwrap();
    age_link(&nested);
    let (_, status) = checked(parent.path(), &nested.join("nested"), &[]);
    assert_eq!(status, 2);
}

#[test]
fn intermediate_regular_file_is_unsafe_not_internal_io() {
    let parent = fixture!();
    let file_path = parent.path().join("file");
    file(&file_path, b"not a directory");
    let (value, status) = checked(parent.path(), &file_path.join("state"), &[]);
    assert_eq!(status, 2);
    assert!(code(&value, "invalid_config"));
    assert!(!code(&value, "inspection_io"));
    let (value, status) = checked(
        parent.path(),
        &parent.path().join("state"),
        &["--config", file_path.join("role.yaml").to_str().unwrap()],
    );
    assert_eq!(status, 2);
    assert_eq!(value["store"]["stamp"], Value::Null);
    assert!(!code(&value, "inspection_io"));
}

#[test]
fn unsafe_registration_links_have_unknown_copy_predictions_for_both_names() {
    for target in ["missing", "source", "directory"] {
        let parent = fixture!();
        let root = parent.path().join("state");
        mkdir(&root);
        file(&parent.path().join("source"), b"{}\n");
        mkdir(&parent.path().join("directory"));
        let config = parent.path().join("standalone.yaml");
        file(
            &config,
            b"schema_version: 1\nkind: standalone\nname: local\nserver: {name: local}\nhost: {name: local, runtime_profiles: {}}\n",
        );
        for name in ["engines.yaml", "custom-engines.yaml"] {
            file(&parent.path().join(name), b"{}\n");
            let link = root.join(name);
            std::os::unix::fs::symlink(parent.path().join(target), &link).unwrap();
            age_link(&link);
        }
        let (value, status) = checked(
            parent.path(),
            &root,
            &["--config", config.to_str().unwrap()],
        );
        assert_eq!(status, 28);
        assert!(code(&value, "registration_presence_unknown"));
        for index in [0, 1] {
            assert_eq!(value["registrations"][index]["would_copy"], Value::Null);
        }
    }
}

#[test]
fn unsupported_filesystem_returns_named_unknown_without_reading() {
    let Some(parent) = protected_fixture(false) else {
        eprintln!("unsupported-filesystem case unavailable: no protected unsupported fixture storage among configured roots");
        return;
    };
    let root = parent.path().join("state");
    database(
        &root.join("server/srv.sqlite3"),
        keystone_store::migrations::latest_version(),
        true,
    );
    let (value, status) = checked(parent.path(), &root, &[]);
    if !complete_visibility() {
        assert_eq!(status, 28);
        assert_eq!(value["ownership"]["state"], "unknown");
        return;
    }
    assert_eq!(status, 28);
    assert!(code(&value, "inspection_unavailable"));
    assert_eq!(value["store"]["stamp"], Value::Null);
    assert_eq!(value["store"]["compatibility"], "unknown");
}

// A separate process owns SQLite's POSIX locks; same-process readers cannot
// establish the pending/exclusive writer boundary.
#[test]
fn preflight_writer_child() {
    use std::io::Write;
    let Some(path) = std::env::var_os("KEYSTONE_PREFLIGHT_WRITER_PATH") else {
        return;
    };
    let mode = std::env::var("KEYSTONE_PREFLIGHT_WRITER_MODE").unwrap();
    if mode == "controller" {
        let guard = keystone_launchers::ControllerLock::acquire(Path::new(&path)).unwrap();
        println!("controller-ready");
        std::io::stdout().flush().unwrap();
        let mut byte = [0];
        std::io::stdin().read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'r']);
        drop(guard);
        return;
    }
    let connection = Connection::open(Path::new(&path)).unwrap();
    connection
        .busy_timeout(std::time::Duration::from_secs(20))
        .unwrap();
    if mode == "wal" {
        connection.execute_batch(&format!("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; UPDATE schema_migrations SET version={};", keystone_store::migrations::latest_version() + 1)).unwrap();
        println!("wal-ready");
        std::io::stdout().flush().unwrap();
        let mut byte = [0];
        std::io::stdin().read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'r']);
        drop(connection);
        return;
    }
    connection
        .execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")
        .unwrap();
    if mode == "reader" {
        connection
            .execute_batch("BEGIN; SELECT MAX(version) FROM schema_migrations;")
            .unwrap();
        println!("reader-ready");
        std::io::stdout().flush().unwrap();
        let mut byte = [0];
        std::io::stdin().read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'r']);
        connection.execute_batch("ROLLBACK").unwrap();
        return;
    }
    if mode == "hot" {
        connection.execute_batch("PRAGMA cache_size=1;").unwrap();
        connection.execute_batch("BEGIN IMMEDIATE; UPDATE schema_migrations SET version=67; UPDATE spill SET bytes=zeroblob(8192);").unwrap();
        // Deliberately crash without Connection::drop and its rollback.
        std::process::exit(86);
    }
    connection
        .execute_batch(if mode == "exclusive" {
            "BEGIN EXCLUSIVE; UPDATE schema_migrations SET version=67;"
        } else {
            "BEGIN IMMEDIATE; UPDATE schema_migrations SET version=67;"
        })
        .unwrap();
    println!("writer-ready");
    std::io::stdout().flush().unwrap();
    if mode == "pending" {
        connection.execute_batch("COMMIT").unwrap();
    }
    let mut byte = [0];
    std::io::stdin().read_exact(&mut byte).unwrap();
    assert_eq!(byte, [b'r']);
}

struct WriterProcess(std::process::Child, Option<std::process::ChildStdin>);
impl WriterProcess {
    fn release(&mut self) {
        use std::io::Write;
        self.1.take().unwrap().write_all(b"r").unwrap();
        assert!(self.0.wait().unwrap().success());
    }
}
impl Drop for WriterProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_writer(path: &Path, mode: &str) -> WriterProcess {
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "preflight_writer_child", "--nocapture"])
        .env("KEYSTONE_PREFLIGHT_WRITER_PATH", path)
        .env("KEYSTONE_PREFLIGHT_WRITER_MODE", mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    WriterProcess(child, Some(input))
}

#[test]
fn genuine_hot_delete_journal_is_unknown_without_rollback_or_stale_stamp() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let path = root.join("server/srv.sqlite3");
    database(&path, 58, false);
    let setup = Connection::open(&path).unwrap();
    setup.execute_batch("CREATE TABLE spill(bytes); WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<100) INSERT INTO spill SELECT randomblob(8192) FROM n;").unwrap();
    drop(setup);
    let mut writer = spawn_writer(&path, "hot");
    assert_eq!(writer.0.wait().unwrap().code(), Some(86));
    let journal = PathBuf::from(format!("{}-journal", path.display()));
    let mut header = [0; 8];
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOATIME | libc::O_NOFOLLOW)
        .open(&journal)
        .unwrap()
        .read_exact(&mut header)
        .unwrap();
    assert_eq!(
        header,
        [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7],
        "fixture must contain a genuine hot rollback journal"
    );
    assert!(fs::metadata(&journal).unwrap().len() > 512);
    let (value, status) = checked(parent.path(), &root, &[]);
    assert_requires_recovery(&value, status);
}

#[test]
fn pending_and_exclusive_writer_processes_never_publish_a_stale_stamp() {
    use std::io::{BufRead, BufReader};
    for mode in ["pending", "exclusive"] {
        let parent = fixture!();
        let root = parent.path().join("state");
        let path = root.join("server/srv.sqlite3");
        database(&path, 58, false);
        // Snapshot hashing opens and closes the database. POSIX locks belong
        // to a process and closing any descriptor would release a local reader's
        // lock, allowing the pending writer to commit during the snapshot.
        let mut reader = if mode == "pending" {
            let mut reader = spawn_writer(&path, "reader");
            let mut lines = BufReader::new(reader.0.stdout.as_mut().unwrap());
            loop {
                let mut line = String::new();
                assert_ne!(lines.read_line(&mut line).unwrap(), 0);
                if line.contains("reader-ready") {
                    break;
                }
            }
            drop(lines);
            let file = OpenOptions::new().read(true).open(&path).unwrap();
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_WRLCK as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            lock.l_start = 0x4000_0002;
            lock.l_len = 510;
            assert_eq!(
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) },
                0
            );
            assert_eq!(lock.l_type, libc::F_RDLCK as libc::c_short);
            assert_eq!(lock.l_pid as u32, reader.0.id());
            Some(reader)
        } else {
            None
        };
        let mut writer = spawn_writer(&path, mode);
        let mut lines = BufReader::new(writer.0.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(
                lines.read_line(&mut line).unwrap(),
                0,
                "writer exited before acquiring its transaction"
            );
            if line.contains("writer-ready") {
                break;
            }
        }
        // Wait for independent kernel evidence of SQLite's PENDING-byte
        // write lock, not merely the child's pre-COMMIT readiness message.
        let file = OpenOptions::new().read(true).open(&path).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_RDLCK as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            lock.l_start = 0x4000_0000;
            lock.l_len = 1;
            assert_eq!(
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) },
                0
            );
            if lock.l_type == libc::F_WRLCK as libc::c_short {
                assert_eq!(lock.l_pid as u32, writer.0.id());
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "writer did not acquire SQLite's pending lock"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (value, status) = checked(parent.path(), &root, &[]);
        assert_requires_recovery(&value, status);
        assert!(writer.0.try_wait().unwrap().is_none());
        if let Some(reader) = &mut reader {
            reader.release();
        }
        writer.release();
    }
}

// T04 T33 T37: even complete namespace IDs cannot make a masked lock table
// authoritative. Namespace/mount cases are conditional on local permission.
#[test]
fn masked_or_namespaced_kernel_lock_evidence_is_unknown_without_file_access() {
    let parent = fixture!();
    let root = parent.path().join("state");
    mkdir(&root.join("server"));
    drop(keystone_store::Store::open(&root.join("server/srv.sqlite3")).unwrap());
    let mask = parent.path().join("masked-locks");
    file(&mask, b"");
    age_access(&mask);
    for restricted_namespace in [false, true] {
        let before = tree(parent.path());
        let mut command = std::process::Command::new("unshare");
        support::isolate(&mut command);
        command.arg("--mount");
        if restricted_namespace {
            command.args(["--pid", "--fork", "--mount-proc"]);
        }
        let script = if restricted_namespace {
            "exec \"$2\" preflight --role standalone --state-dir \"$3\" --json"
        } else {
            "mount --bind \"$1\" /proc/locks 2>/dev/null || exit 77; exec \"$2\" preflight --role standalone --state-dir \"$3\" --json"
        };
        let output = command
            .args(["sh", "-c", script, "preflight-kernel-evidence"])
            .arg(&mask)
            .arg(support::keystone().get_program())
            .arg(&root)
            .env("HOME", parent.path())
            .env("XDG_CONFIG_HOME", parent.path().join("legacy"))
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("kernel evidence mount case unavailable: unshare not installed");
                return;
            }
            Err(error) => panic!("{error}"),
        };
        assert_eq!(tree(parent.path()), before);
        if output.status.code() == Some(77)
            || String::from_utf8_lossy(&output.stderr).contains("Operation not permitted")
        {
            eprintln!("kernel evidence mount case unavailable: private namespace/mount denied");
            continue;
        }
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(28), "{value}");
        assert_eq!(value["ownership"]["state"], "unknown");
        assert_eq!(value["store"]["stamp"], Value::Null);
        assert_eq!(value["store"]["compatibility"], "unknown");
        assert!(code(
            &value,
            if restricted_namespace {
                "ownership_visibility_restricted"
            } else {
                "ownership_unavailable"
            }
        ));
    }
}

// T03 T37: exercise umask 002 only in a child, never in the parallel harness.
#[test]
fn fixture_directories_ignore_permissive_umask_without_changing_ancestors() {
    const CHILD: &str = "KEYSTONE_PREFLIGHT_UMASK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "fixture_directories_ignore_permissive_umask_without_changing_ancestors",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1");
        let output = support::process::output_within(&mut child, Duration::from_secs(5));
        assert!(output.status.success(), "{output:?}");
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    unsafe { libc::umask(0o002) };
    let parent = fixture!();
    let ancestor = parent.path().parent().unwrap();
    let ancestor_mode = fs::metadata(ancestor).unwrap().mode();
    mkdir(&parent.path().join("first/second/state/server"));
    for (path, entry) in tree(parent.path()) {
        assert_eq!(entry.mode & 0o7777, 0o700, "{}", path.display());
    }
    assert_eq!(fs::metadata(ancestor).unwrap().mode(), ancestor_mode);
}
