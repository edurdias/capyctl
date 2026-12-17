//! T73–T75: realistic edit, interruption, consent and delivery boundaries.
use super::*;
use std::{io::Write, path::Path, process::Stdio};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omp_migration_comments_and_modes() {
    let f = user_fixture!(false, false);
    let dir = f.home.path().join(".omp/agent");
    fs::create_dir_all(&dir).unwrap();
    for legacy in ["settings.json", "agent.db"] {
        fs::write(dir.join(legacy), "legacy").unwrap();
        f.fail(
            &["omp", "--make-default", "older", "--yes", "--json"],
            5,
            "Start omp once",
        );
        assert!(!dir.join("config.yml").exists() && f.wire.keys.lock().unwrap().is_empty());
        f.ok(&["omp", "--yes", "--json"]);
        f.ok(&["omp", "--remove", "--yes", "--json"]);
        fs::remove_file(dir.join(legacy)).unwrap();
    }
    let path = dir.join("models.yml");
    fs::write(&path, "# introductory comment\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    fs::write(dir.join("config.yml"), "").unwrap();
    f.ok(&["omp", "--make-default", "older", "--yes", "--json"]);
    let mut block = fs::read_to_string(&path)
        .unwrap()
        .replace("providers:\n", "providers: # configured providers\n")
        .replace(
            "  keystone:\n",
            "  keystone: # managed route list\n    # declared locally\n",
        );
    block.push_str("  # separately maintained provider\n  unrelated: {models: []}\n");
    fs::write(&path, block).unwrap();
    f.wire.extra.store(true, Ordering::Relaxed);
    f.ok(&["omp", "--refresh", "--yes", "--json"]);
    let after = fs::read_to_string(&path).unwrap();
    assert!(after.contains("  keystone:\n") && after.contains("new-route"));
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
    f.ok(&["omp", "--remove", "--yes", "--json"]);
    let final_text = fs::read_to_string(&path).unwrap();
    assert!(
        final_text.contains("# introductory comment")
            && final_text.contains("# separately maintained provider")
            && final_text.contains("# configured providers")
            && final_text.contains("# managed route list")
            && final_text.contains("# declared locally")
            && !final_text.contains("keystone:")
            && final_text.contains("unrelated:")
    );
    assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o640);
    assert!(fs::read(dir.join("config.yml")).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_primary_group_and_tilde_agent_directory() {
    use std::os::unix::process::CommandExt;
    let f = user_fixture!(false, false);
    let dir = f.home.path().join("custom");
    fs::create_dir(&dir).unwrap();
    let p = dir.join("models.json");
    fs::write(&p, "{\"providers\":{\"other\":{}}}").unwrap();
    let m = fs::metadata(&dir).unwrap();
    let private =
        keystone_adapters::owner_only::system_private_group(m.gid(), m.uid()) == Some(true);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o775)).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o664)).unwrap();
    if !private {
        let denied = f
            .command(&["pi", "--yes", "--json"])
            .env("PI_CODING_AGENT_DIR", "~/custom")
            .output()
            .unwrap();
        assert_eq!(denied.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&denied.stderr).contains("harness_storage_unsafe"));
        // Still exercise umask 002 and ~/ on machines without private groups.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let mode = if private { 0o664 } else { 0o644 };
    let mut c = f.command(&["pi", "--yes", "--json"]);
    c.env("PI_CODING_AGENT_DIR", "~/custom");
    // SAFETY: umask is async-signal-safe and only adjusts the child, not other tests.
    unsafe {
        c.pre_exec(|| {
            libc::umask(0o002);
            Ok(())
        });
    }
    let o = c.output().unwrap();
    assert!(
        o.status.success(),
        "{:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["file"], p.to_str().unwrap());
    assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, mode);
    assert_eq!(
        fs::metadata(v["key_file"].as_str().unwrap())
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );
    f.ok(&["pi", "--remove", "--yes", "--json"]);
    assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, mode);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_refusals_leave_owned_files_unchanged() {
    let f = user_fixture!(false, false);
    let v = f.ok(&["pi", "--yes", "--json"]);
    let path = PathBuf::from(v["file"].as_str().unwrap());
    let original = fs::read(&path).unwrap();
    for (body, exit, code) in [
        (
            json!({"data":[{"id":"e","keystone":{"api":"embeddings"}}]}),
            2,
            "harness_no_chat_models",
        ),
        (json!({"data":[{"id":false}]}), 13, "internal"),
        (
            json!({"data":[{"id":"x".repeat(1024*1024)}]}),
            13,
            "internal",
        ),
    ] {
        *f.wire.discovery.lock().unwrap() = Some(body);
        f.fail(&["pi", "--refresh", "--yes", "--json"], exit, code);
        assert!(fs::read(&path).unwrap() == original);
    }
    f.ok(&["pi", "--remove", "--yes", "--json"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsafe_files_refused_before_issuance() {
    let f = user_fixture!(false, false);
    let dir = f.home.path().join(".pi/agent");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("models.json");
    for text in [
        "{\"providers\":{},\"providers\":{}}",
        "{/* keep */\"providers\":{}}",
    ] {
        fs::write(&path, text).unwrap();
        f.fail(
            &["pi", "--force", "--yes", "--json"],
            2,
            "harness_storage_unsafe",
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
    fs::write(&path, "{}").unwrap();
    fs::hard_link(&path, dir.join("another")).unwrap();
    f.fail(
        &["pi", "--force", "--yes", "--json"],
        2,
        "harness_storage_unsafe",
    );
    assert!(f.wire.keys.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_record_and_wrong_mode_key_recover_by_id() {
    let f = user_fixture!(false, false);
    let v = f.ok(&["pi", "--yes", "--json"]);
    fs::write(v["registration_file"].as_str().unwrap(), "{").unwrap();
    let status = f.ok(&["pi", "--status", "--json"]);
    assert_eq!(status["registration_state"], "corrupt");
    assert_eq!(status["key_id"], ID);
    let replacement = f.ok(&["pi", "--force", "--yes", "--json"]);
    assert_eq!(replacement["old_key_id"], ID);
    assert_ne!(v["key_name"], replacement["key_name"]);
    assert_eq!(f.wire.revoked.load(Ordering::Relaxed), 1);
    fs::set_permissions(
        replacement["key_file"].as_str().unwrap(),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    f.ok(&["pi", "--remove", "--yes", "--json"]);
    assert!(f.wire.keys.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupt_remove_names_the_remaining_provider_and_key_reference() {
    let f = user_fixture!(false, false);
    let v = f.ok(&["pi", "--yes", "--json"]);
    fs::write(v["registration_file"].as_str().unwrap(), "{").unwrap();
    let result = f.ok(&["pi", "--remove", "--force", "--yes", "--json"]);
    assert_eq!(result["revocation"], "revoked");
    for field in [
        "providers.keystone",
        v["file"].as_str().unwrap(),
        v["key_file"].as_str().unwrap(),
    ] {
        assert!(result["manual_cleanup"].as_str().unwrap().contains(field));
    }
    assert!(!Path::new(v["key_file"].as_str().unwrap()).exists());
    assert!(f.wire.keys.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_create_leaves_no_intent_blocking_retry() {
    let f = user_fixture!(false, false);
    f.wire.refuse_create.store(true, Ordering::Relaxed);
    f.fail(&["pi", "--yes", "--json"], 2, "command_rejected");
    assert!(!f
        .home
        .path()
        .join(".config/keystone/harnesses/pi/owner.json")
        .exists());
    f.wire.refuse_create.store(false, Ordering::Relaxed);
    assert_eq!(f.ok(&["pi", "--yes", "--json"])["configured"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdin_key_https_warning_and_nonloopback_bind() {
    let f = user_fixture!(false, false);
    let addr = format!("{}:{}", std::net::Ipv4Addr::new(192, 0, 2, 88), 32100);
    *f.wire.reported_bind.lock().unwrap() = Some(addr.clone());
    assert_eq!(
        f.ok(&["omp", "--dry-run", "--json"])["endpoint"],
        format!("http://{addr}/v1")
    );
    for scheme in ["https", "http"] {
        let ep = format!("{scheme}://{}/v1", f.wire.bind);
        let mut c = f.command(&[
            "pi",
            "--endpoint",
            &ep,
            "--key-stdin",
            "--key-id",
            ID,
            "--yes",
            "--json",
        ]);
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{KEY}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!String::from_utf8_lossy(&out.stderr).contains(KEY));
        if scheme == "https" {
            assert_eq!(out.status.code(), Some(13));
            assert!(!String::from_utf8_lossy(&out.stderr).contains("connection is not encrypted"));
        } else {
            assert!(out.status.success());
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(v["key_id"], ID);
            assert_eq!(v["warnings"].as_array().unwrap().len(), 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncertain_create_never_revokes_by_name() {
    let f = user_fixture!(false, false);
    f.wire.lose_reply.store(true, Ordering::Relaxed);
    f.fail(&["pi", "--yes", "--json"], 13, "internal");
    let info = f.ok(&["pi", "--status", "--json"]);
    assert!(info["key_id"].is_null());
    assert_eq!(info["key_name"], f.wire.keys.lock().unwrap()[0]);
    f.fail(&["pi", "--remove", "--yes", "--json"], 3, ID);
    assert_eq!(f.wire.revoked.load(Ordering::Relaxed), 0);
    f.wire.keys.lock().unwrap().clear();
    f.ok(&[
        "pi",
        "--remove",
        "--revocation-confirmed",
        "--yes",
        "--json",
    ]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_no_on_terminal_does_not_issue_a_key() {
    use std::{fs::File, os::fd::FromRawFd};
    let f = user_fixture!(false, false);
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes each output FD, and each File takes ownership once.
    let (mut input, terminal) = unsafe {
        assert_eq!(
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null()
            ),
            0
        );
        (File::from_raw_fd(master), File::from_raw_fd(slave))
    };
    let mut c = f.command(&["pi"]);
    let mut child = c
        .stdin(terminal.try_clone().unwrap())
        .stderr(terminal)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    input.write_all(b"\n").unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(2));
    assert!(f.wire.keys.lock().unwrap().is_empty());
    assert!(!f.home.path().join(".pi").exists());
}

#[test]
fn root_never_resolves_paths_or_issues_keys() {
    if !nix::unistd::geteuid().is_root() {
        eprintln!("skipped: requires UID 0");
        return;
    }
    let o = support::keystone()
        .env_remove("HOME")
        .args(["pi", "--status", "--json"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("not root"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_configuration_is_recovered_without_issuing_another_key() {
    use sha2::{Digest, Sha256};
    let f = user_fixture!(false, false);
    let receipt = f.ok(&["pi", "--yes", "--json"]);
    let path = PathBuf::from(receipt["file"].as_str().unwrap());
    let state = PathBuf::from(receipt["registration_file"].as_str().unwrap())
        .parent()
        .unwrap()
        .to_owned();
    let original = fs::read(&path).unwrap();
    let interrupted = b"{\"providers\":{}}";
    let digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    // Simulate a crash immediately after one target rename, then again
    // after the last rename was committed but before scratch was deleted.
    for committed in [false, true] {
        let stage = state.join("undo-0");
        let marker = state.join("transaction.json");
        fs::write(&stage, &original).unwrap();
        fs::write(&marker,serde_json::to_vec(&json!({"committed":committed,"entries":[{"path":path,"private":false,"mode":384,"before":digest(&original),"after":digest(interrupted),"after_mode":384}]})).unwrap()).unwrap();
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, interrupted).unwrap();
        assert_eq!(
            f.ok(&["pi", "--status", "--json"])["transaction"],
            "interrupted"
        );
        if committed {
            f.fail(
                &["pi", "--refresh", "--yes", "--json"],
                2,
                "harness_config_conflict",
            );
        } else {
            assert_eq!(
                f.ok(&["pi", "--refresh", "--yes", "--json"])["transaction"],
                "recovered"
            );
        }
        assert!(
            fs::read(&path).unwrap()
                == if committed {
                    interrupted.as_slice()
                } else {
                    &original
                }
        );
        assert!(!stage.exists() && !marker.exists());
        assert_eq!(f.wire.keys.lock().unwrap().len(), 1);
    }
}

#[test]
fn foreign_owned_agent_file_is_refused_even_with_force() {
    use std::os::unix::{fs::chown, process::CommandExt};
    if !nix::unistd::geteuid().is_root() {
        eprintln!("skipped: creating a foreign-owned regular file requires UID 0");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("agent");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("models.json"), "{}").unwrap();
    let uid = 65534;
    if chown(home.path(), Some(uid), Some(uid))
        .and_then(|_| chown(&dir, Some(uid), Some(uid)))
        .is_err()
    {
        eprintln!("skipped: this UID namespace cannot map another owner");
        return;
    }
    // Install an executable under a traversable temporary parent so a root
    // checkout's own private /root path cannot determine the outcome.
    let bin = home.path().join("keystone");
    fs::copy(support::keystone().get_program(), &bin).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::new(bin);
    let out = support::isolate(&mut command)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .uid(uid)
        .gid(uid)
        .args(["pi", "--force", "--yes", "--json", "--harness-dir"])
        .arg(dir)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("harness_storage_unsafe"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_store_cannot_revoke_the_original_key() {
    let f = user_fixture!(false, false);
    f.ok(&["pi", "--yes", "--json"]);
    f.wire.other_store.store(true, Ordering::Relaxed);
    f.fail(
        &["pi", "--refresh", "--yes", "--json"],
        2,
        "harness_config_conflict",
    );
    f.fail(
        &["pi", "--remove", "--yes", "--json"],
        3,
        "harness_revocation_pending",
    );
    assert_eq!(f.wire.revoked.load(Ordering::Relaxed), 0);
    f.wire.other_store.store(false, Ordering::Relaxed);
    assert_eq!(
        f.ok(&["pi", "--remove", "--yes", "--json"])["revocation"],
        "revoked"
    );
}
