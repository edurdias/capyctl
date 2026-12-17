use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};

struct Store {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Store {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("models");
        std::fs::create_dir_all(&root).unwrap();
        Self { _dir: dir, root }
    }
    fn checkpoint(&self, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let path = self.root.join(name);
        for (file, bytes) in files {
            let file = path.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}

const FILES: &[(&str, &[u8])] = &[
    ("config.json", b"{\"model_type\":\"toy\"}"),
    ("model-00001-of-00002.safetensors", b"weights-one"),
    ("model-00002-of-00002.safetensors", b"weights-two!"),
    ("tokenizer.json", b"{}"),
    ("nested/extra.txt", b"extra"),
];

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Set a file's modification time back to what it was, leaving its change time
/// at "now": what an in-place rewrite that hides itself looks like.
fn restore_mtime(path: &Path, st: &std::fs::Metadata) {
    use std::os::unix::fs::MetadataExt;
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let times = [
        libc::timespec {
            tv_sec: st.atime(),
            tv_nsec: st.atime_nsec(),
        },
        libc::timespec {
            tv_sec: st.mtime(),
            tv_nsec: st.mtime_nsec(),
        },
    ];
    // SAFETY: valid path and two timespecs.
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) },
        0
    );
}

// T14: the digest is the documented canonical encoding over sorted relative
// paths, sizes and file hashes; weights are the weight files' sizes.
#[test]
fn the_digest_is_the_canonical_manifest_encoding() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let measured = CheckpointVerifier::in_memory()
        .measure(&store.root, &checkpoint)
        .unwrap();
    let mut sorted: Vec<_> = FILES.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut canonical = MANIFEST_DOMAIN.to_vec();
    for (path, bytes) in &sorted {
        canonical.extend_from_slice(path.as_bytes());
        canonical.push(0);
        canonical.extend_from_slice(bytes.len().to_string().as_bytes());
        canonical.push(0);
        canonical.extend_from_slice(sha(bytes).as_bytes());
        canonical.push(b'\n');
    }
    assert_eq!(
        measured.manifest.digest,
        format!("sha256:{}", sha(&canonical))
    );
    assert!(keystone_config::effective::is_checkpoint_digest(
        &measured.manifest.digest
    ));
    assert_eq!(measured.manifest.weights_bytes, 11 + 12);
    assert_eq!(measured.manifest.entries.len(), FILES.len());
    assert!(measured.full_rehash, "first placement hashes in full");
}

// T22: two hosts holding the same bytes agree, whatever their stat identity,
// store location or tool metadata.
#[test]
fn the_same_bytes_give_the_same_digest_on_any_host() {
    let first = Store::new();
    let second = Store::new();
    let a = first.checkpoint("toy", FILES);
    let b = second.checkpoint("elsewhere/toy", FILES);
    std::fs::create_dir_all(b.join(".cache/huggingface")).unwrap();
    std::fs::write(b.join(".cache/huggingface/download.metadata"), "etag 1").unwrap();
    std::fs::write(b.join(".gitattributes"), "*.safetensors lfs").unwrap();
    let verifier = CheckpointVerifier::in_memory();
    assert_eq!(
        verifier.measure(&first.root, &a).unwrap().manifest.digest,
        verifier.measure(&second.root, &b).unwrap().manifest.digest
    );
}

// T34 (Q9): an unchanged checkpoint is verified by stat identity plus a small
// file rehash; a changed file forces a full rehash and a stale digest is refused.
#[test]
fn a_changed_file_forces_a_full_rehash_and_the_stale_digest_is_refused() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let verifier = CheckpointVerifier::in_memory();
    let recorded = verifier
        .measure(&store.root, &checkpoint)
        .unwrap()
        .manifest
        .digest;
    let again = verifier
        .verify(&store.root, &checkpoint, &recorded)
        .unwrap();
    assert!(!again.full_rehash, "unchanged files reuse the cache");
    // Same size, modification time set back: only the change time moves.
    let shard = checkpoint.join("model-00001-of-00002.safetensors");
    let before = std::fs::metadata(&shard).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&shard, b"WEIGHTS-ONE").unwrap();
    restore_mtime(&shard, &before);
    assert_eq!(
        verifier
            .verify(&store.root, &checkpoint, &recorded)
            .unwrap_err(),
        CheckpointError::Mismatch
    );
    let measured = verifier.measure(&store.root, &checkpoint).unwrap();
    assert_ne!(measured.manifest.digest, recorded);
    // A changed small file is caught even when it keeps its whole identity in
    // the cache: small files are always rehashed.
    let current = measured.manifest.digest;
    let key = checkpoint
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    {
        let mut memory = verifier.memory.lock().unwrap();
        let record = memory.get_mut(&key).unwrap();
        let config = record
            .files
            .iter_mut()
            .find(|f| f.path == "config.json")
            .unwrap();
        config.sha256 = Some(sha(b"a forged cached hash"));
    }
    let rehashed = verifier.verify(&store.root, &checkpoint, &current).unwrap();
    assert!(rehashed.full_rehash);
}

// T30 (ADR 0028 §7): Prepare reads the digest the cache already proves and
// never hashes a checkpoint in full: nothing measured, or a changed file,
// has no known digest; measuring again makes it known.
#[test]
fn a_known_digest_comes_from_the_cache_only() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let verifier = CheckpointVerifier::in_memory();
    assert_eq!(verifier.known_digest(&store.root, &checkpoint), None);
    let recorded = verifier
        .measure(&store.root, &checkpoint)
        .unwrap()
        .manifest
        .digest;
    assert_eq!(
        verifier.known_digest(&store.root, &checkpoint),
        Some(recorded.clone())
    );
    let shard = checkpoint.join("model-00001-of-00002.safetensors");
    let before = std::fs::metadata(&shard).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&shard, b"WEIGHTS-ONE").unwrap();
    restore_mtime(&shard, &before);
    assert_eq!(verifier.known_digest(&store.root, &checkpoint), None);
    let measured = verifier.measure(&store.root, &checkpoint).unwrap();
    assert_ne!(measured.manifest.digest, recorded);
    assert_eq!(
        verifier.known_digest(&store.root, &checkpoint),
        Some(measured.manifest.digest)
    );
}

// T30 (ADR 0028 §7, owner decision 10): reading a known digest changes nothing
// on the host: an absent cache directory stays absent; measuring creates it,
// and a fresh verifier then reads the persisted record without writing.
#[test]
fn a_known_digest_never_creates_the_cache_directory() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let state = tempfile::tempdir().unwrap();
    let cache = state.path().join("checkpoint-cache");
    let verifier = CheckpointVerifier::with_cache_dir(cache.clone());
    assert_eq!(verifier.known_digest(&store.root, &checkpoint), None);
    assert!(!cache.exists());
    let recorded = verifier
        .measure(&store.root, &checkpoint)
        .unwrap()
        .manifest
        .digest;
    assert!(cache.is_dir());
    let restarted = CheckpointVerifier::with_cache_dir(cache.clone());
    let entries = || std::fs::read_dir(&cache).unwrap().count();
    let before = entries();
    assert_eq!(
        restarted.known_digest(&store.root, &checkpoint),
        Some(recorded)
    );
    assert_eq!(entries(), before);
}

// T34: added or removed files change the manifest and force a full rehash.
#[test]
fn an_added_or_removed_file_changes_the_digest() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let verifier = CheckpointVerifier::in_memory();
    let recorded = verifier
        .measure(&store.root, &checkpoint)
        .unwrap()
        .manifest
        .digest;
    std::fs::write(checkpoint.join("generation_config.json"), "{}").unwrap();
    let added = verifier.measure(&store.root, &checkpoint).unwrap();
    assert!(added.full_rehash);
    assert_ne!(added.manifest.digest, recorded);
    std::fs::remove_file(checkpoint.join("generation_config.json")).unwrap();
    std::fs::remove_file(checkpoint.join("nested/extra.txt")).unwrap();
    assert_ne!(
        verifier
            .measure(&store.root, &checkpoint)
            .unwrap()
            .manifest
            .digest,
        recorded
    );
}

// T33 (Q9): the per-host cache survives an agent restart.
#[test]
fn the_cache_persists_across_verifier_restarts() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let cache = tempfile::tempdir().unwrap();
    let first = CheckpointVerifier::with_cache_dir(cache.path().join("checkpoints"));
    let recorded = first
        .measure(&store.root, &checkpoint)
        .unwrap()
        .manifest
        .digest;
    let mode = std::fs::metadata(cache.path().join("checkpoints"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    let restarted = CheckpointVerifier::with_cache_dir(cache.path().join("checkpoints"));
    let verified = restarted
        .verify(&store.root, &checkpoint, &recorded)
        .unwrap();
    assert!(!verified.full_rehash);
}

// T37 T33: ADR 0014 §7. The stat cache is trusted evidence (a cached hash
// skips rehashing), so it is used only from a private directory this user owns
// that is not a symlink, and only from private files: a cache another account
// could plant or redirect is ignored, never believed, and never written.
#[test]
fn the_cache_is_used_only_from_a_private_directory_and_files() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let cache = tempfile::tempdir().unwrap();
    // A symlinked cache directory is neither written nor read.
    let real = cache.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    let linked = cache.path().join("linked");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    let verifier = CheckpointVerifier::with_cache_dir(linked.clone());
    let recorded = verifier
        .measure(&store.root, &checkpoint)
        .unwrap()
        .manifest
        .digest;
    assert_eq!(
        std::fs::read_dir(&real).unwrap().count(),
        0,
        "nothing written through a link"
    );
    // A group- or other-writable directory is not trusted either.
    let shared = cache.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    CheckpointVerifier::with_cache_dir(shared.clone())
        .measure(&store.root, &checkpoint)
        .unwrap();
    assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 0);
    // A private directory is used, and a planted cache file that is a symlink
    // or writable by others is ignored on read (a full rehash follows).
    let private = cache.path().join("private");
    CheckpointVerifier::with_cache_dir(private.clone())
        .measure(&store.root, &checkpoint)
        .unwrap();
    let file = std::fs::read_dir(&private)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
    let restarted = CheckpointVerifier::with_cache_dir(private.clone());
    assert!(
        restarted
            .verify(&store.root, &checkpoint, &recorded)
            .unwrap()
            .full_rehash
    );
    let moved = cache.path().join("moved.json");
    std::fs::rename(&file, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &file).unwrap();
    let restarted = CheckpointVerifier::with_cache_dir(private);
    assert!(
        restarted
            .verify(&store.root, &checkpoint, &recorded)
            .unwrap()
            .full_rehash
    );
}

// T37, ADR 0014 §7: links are followed only inside the model store (the Hugging
// Face snapshot layout); the manifest names the link, with the target's bytes.
#[test]
fn links_inside_the_store_are_followed_as_the_hugging_face_layout() {
    let store = Store::new();
    let blobs = store.root.join("hub/models--toy/blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let snapshot = store.root.join("hub/models--toy/snapshots/abc");
    std::fs::create_dir_all(&snapshot).unwrap();
    for (name, bytes) in FILES.iter().filter(|(name, _)| !name.contains('/')) {
        std::fs::write(blobs.join(sha(bytes)), bytes).unwrap();
        symlink(format!("../../blobs/{}", sha(bytes)), snapshot.join(name)).unwrap();
    }
    let plain = Store::new();
    let copy = plain.checkpoint(
        "toy",
        &FILES
            .iter()
            .copied()
            .filter(|(name, _)| !name.contains('/'))
            .collect::<Vec<_>>(),
    );
    let verifier = CheckpointVerifier::in_memory();
    assert_eq!(
        verifier
            .measure(&store.root, &snapshot)
            .unwrap()
            .manifest
            .digest,
        verifier
            .measure(&plain.root, &copy)
            .unwrap()
            .manifest
            .digest
    );
    // A checkpoint path that is itself a link inside the store is fine.
    symlink(&snapshot, store.root.join("toy")).unwrap();
    assert!(verifier
        .measure(&store.root, &store.root.join("toy"))
        .is_ok());
}

// T37, ADR 0014 §7: escapes are refused, never followed (chains: A5).
#[test]
fn links_that_escape_the_store_or_name_directories_are_refused() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "not a checkpoint").unwrap();
    type Case<'a> = &'a dyn Fn(&Path, &Path);
    let cases: &[Case] = &[
        &|checkpoint, _| {
            symlink(
                outside.path().join("secret"),
                checkpoint.join("escape.json"),
            )
            .unwrap()
        },
        &|checkpoint, _| {
            symlink(
                "../../../../../../../../etc/hostname",
                checkpoint.join("up.json"),
            )
            .unwrap()
        },
        &|checkpoint, store| {
            std::fs::create_dir_all(store.join("other")).unwrap();
            symlink(store.join("other"), checkpoint.join("dir")).unwrap()
        },
        &|checkpoint, _| symlink(checkpoint.join("missing"), checkpoint.join("dangling")).unwrap(),
    ];
    for (index, case) in cases.iter().enumerate() {
        let store = Store::new();
        let checkpoint = store.checkpoint("toy", FILES);
        case(&checkpoint, &store.root);
        let error = CheckpointVerifier::in_memory()
            .measure(&store.root, &checkpoint)
            .unwrap_err();
        assert!(
            matches!(
                error,
                CheckpointError::UnsafeFile | CheckpointError::Changed
            ),
            "case {index}: {error:?}"
        );
    }
}

// #226: the page cache drop advises every file a measurement reads (a link
// inside the store as the file it names, under the link's path) and nothing
// else, with the real `posix_fadvise` as with any advice.
#[test]
fn the_page_cache_drop_advises_every_file_of_the_checkpoint() {
    use crate::page_cache::PageCacheAdvice;
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    std::fs::create_dir_all(store.root.join("blobs")).unwrap();
    std::fs::write(store.root.join("blobs/shared.bin"), b"shared").unwrap();
    symlink("../blobs/shared.bin", checkpoint.join("linked.bin")).unwrap();
    std::fs::write(checkpoint.join(".gitattributes"), b"metadata").unwrap();
    let advised = Mutex::new(Vec::new());
    let dropped = drop_page_cache(&store.root, &checkpoint, &|path, fd| {
        advised.lock().unwrap().push(path.to_owned());
        crate::page_cache::Fadvise.dont_need(path, fd)
    })
    .unwrap();
    let mut expected: Vec<&str> = FILES.iter().map(|(name, _)| *name).collect();
    expected.push("linked.bin");
    expected.sort_unstable();
    assert_eq!(*advised.lock().unwrap(), expected);
    assert_eq!(
        dropped,
        PageCacheDrop {
            advised: expected.len() as u64,
            failed: 0,
            first_errno: None,
        }
    );
    // A failing advice is counted, with its error, and the rest go on.
    let failing = drop_page_cache(&store.root, &checkpoint, &|_, _| {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    })
    .unwrap();
    assert_eq!(
        failing,
        PageCacheDrop {
            advised: 0,
            failed: expected.len() as u64,
            first_errno: Some(libc::EIO),
        }
    );
}

// T37 (#226, ADR 0014 §7): the page cache drop is confined exactly as a
// measurement: a checkpoint with a link out of the store is refused whole,
// and no file of it is advised.
#[test]
fn the_page_cache_drop_never_leaves_the_store() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "not a checkpoint").unwrap();
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    symlink(
        outside.path().join("secret"),
        checkpoint.join("escape.json"),
    )
    .unwrap();
    let advised = Mutex::new(0);
    let error = drop_page_cache(&store.root, &checkpoint, &|_, _| {
        *advised.lock().unwrap() += 1;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error, CheckpointError::UnsafeFile);
    assert_eq!(*advised.lock().unwrap(), 0);
}

// T37, SPEC §13.3: the checkpoint must be a directory; the model store itself,
// a missing path and a relative path are refused.
#[test]
fn a_checkpoint_that_is_not_a_directory_below_a_root_is_refused() {
    let store = Store::new();
    let verifier = CheckpointVerifier::in_memory();
    for checkpoint in [
        store.root.clone(),
        store.root.join("missing"),
        PathBuf::from("relative/toy"),
        PathBuf::from("/"),
    ] {
        assert_eq!(
            verifier.measure(&store.root, &checkpoint).unwrap_err(),
            CheckpointError::InvalidRoot,
            "{checkpoint:?}"
        );
    }
}

// T37 (found live 2026-10-03: the guides name an absolute path as a model): a
// checkpoint outside the model store is measured inside its own root, the
// Hugging Face repository directory of a cache snapshot, else its parent, with
// links confined there. It measures as the same bytes stored plainly.
#[test]
fn a_checkpoint_outside_the_model_store_is_measured_inside_its_own_root() {
    let store = Store::new();
    let verifier = CheckpointVerifier::in_memory();
    let plain = Store::new();
    let flat: Vec<_> = FILES
        .iter()
        .copied()
        .filter(|(name, _)| !name.contains('/'))
        .collect();
    let copy = plain.checkpoint("toy", &flat);
    let expected = verifier
        .measure(&plain.root, &copy)
        .unwrap()
        .manifest
        .digest;
    // A Hugging Face cache outside the store: snapshot files link to the
    // repository's blobs, and a large one on to the hub's shared blobs.
    let cache = tempfile::tempdir().unwrap();
    let hub = cache.path().join("hub");
    std::fs::create_dir(&hub).unwrap();
    std::fs::set_permissions(&hub, std::fs::Permissions::from_mode(0o700)).unwrap();
    let repository = hub.join("models--org--toy");
    let blobs = repository.join("blobs");
    let snapshot = repository.join("snapshots/abc");
    std::fs::create_dir_all(&blobs).unwrap();
    std::fs::create_dir_all(&snapshot).unwrap();
    for (index, (name, bytes)) in flat.iter().enumerate() {
        let digest = sha(bytes);
        if index == 1 {
            let shared = hub.join("blobs").join(&digest[..2]);
            std::fs::create_dir_all(&shared).unwrap();
            std::fs::write(shared.join(&digest), bytes).unwrap();
            symlink(
                format!("../../blobs/{}/{digest}", &digest[..2]),
                blobs.join(&digest),
            )
            .unwrap();
        } else {
            std::fs::write(blobs.join(&digest), bytes).unwrap();
        }
        symlink(format!("../../blobs/{digest}"), snapshot.join(name)).unwrap();
    }
    assert_eq!(
        verifier
            .measure(&store.root, &snapshot)
            .unwrap()
            .manifest
            .digest,
        expected
    );
    assert_eq!(
        verifier.size(&store.root, &snapshot).unwrap().weights_bytes,
        verifier.size(&plain.root, &copy).unwrap().weights_bytes
    );
    // A plain directory outside the store.
    let outside = tempfile::tempdir().unwrap();
    std::fs::set_permissions(outside.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let elsewhere = outside.path().join("toy");
    std::fs::create_dir_all(&elsewhere).unwrap();
    for (name, bytes) in &flat {
        std::fs::write(elsewhere.join(name), bytes).unwrap();
    }
    assert_eq!(
        verifier
            .measure(&store.root, &elsewhere)
            .unwrap()
            .manifest
            .digest,
        expected
    );
    // A link out of its own root is refused, as one out of the store is.
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("secret"), "not a checkpoint").unwrap();
    symlink(other.path().join("secret"), elsewhere.join("escape.json")).unwrap();
    assert_eq!(
        verifier.measure(&store.root, &elsewhere).unwrap_err(),
        CheckpointError::UnsafeFile
    );
}

// T37 (ADR 0014 open issue 3): a checkpoint outside the model store whose root
// other users may write is refused, and a draft model stays inside its own
// approved root.
#[test]
fn an_outside_root_others_may_write_or_a_drafter_outside_its_root_is_refused() {
    let store = Store::new();
    let verifier = CheckpointVerifier::in_memory();
    let outside = tempfile::tempdir().unwrap();
    let shared = outside.path().join("shared");
    let checkpoint = shared.join("toy");
    std::fs::create_dir_all(&checkpoint).unwrap();
    std::fs::write(checkpoint.join("config.json"), "{}").unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        verifier.measure(&store.root, &checkpoint).unwrap_err(),
        CheckpointError::InvalidRoot
    );
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(verifier.measure(&store.root, &checkpoint).is_ok());
    let drafter = keystone_config::effective::DrafterLocation {
        root: store.root.clone(),
        path: checkpoint.clone(),
        outside_root_allowed: false,
    };
    assert_eq!(
        verifier.drafter_weights(Some(&drafter)).unwrap_err(),
        CheckpointError::InvalidRoot
    );
}

// T37: the manifest cannot encode names with newlines, and special files are not
// checkpoint content.
#[test]
fn unencodable_names_and_special_files_are_refused() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    std::fs::write(checkpoint.join("bad\nname"), "x").unwrap();
    assert_eq!(
        CheckpointVerifier::in_memory()
            .measure(&store.root, &checkpoint)
            .unwrap_err(),
        CheckpointError::UnsafeFile
    );
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let fifo = CString::new(checkpoint.join("pipe").as_os_str().as_bytes()).unwrap();
    // SAFETY: valid path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert_eq!(
        CheckpointVerifier::in_memory()
            .measure(&store.root, &checkpoint)
            .unwrap_err(),
        CheckpointError::UnsafeFile
    );
}

#[test]
fn verify_refuses_an_expectation_that_is_not_a_digest() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    assert_eq!(
        CheckpointVerifier::in_memory()
            .verify(&store.root, &checkpoint, "sha256:model")
            .unwrap_err(),
        CheckpointError::Mismatch
    );
}

// Performance evidence (not a gate): single-file hash throughput of this build.
#[test]
#[ignore = "throughput measurement; run with --ignored --nocapture in release"]
fn hash_throughput() {
    let store = Store::new();
    let checkpoint = store.root.join("big");
    std::fs::create_dir_all(&checkpoint).unwrap();
    let block = vec![7u8; 1 << 20];
    for shard in 0..4 {
        let mut file =
            std::fs::File::create(checkpoint.join(format!("s{shard}.safetensors"))).unwrap();
        for _ in 0..512 {
            std::io::Write::write_all(&mut file, &block).unwrap();
        }
    }
    let verifier = CheckpointVerifier::in_memory();
    let started = std::time::Instant::now();
    let measured = verifier.measure(&store.root, &checkpoint).unwrap();
    let full = started.elapsed();
    let started = std::time::Instant::now();
    verifier
        .verify(&store.root, &checkpoint, &measured.manifest.digest)
        .unwrap();
    let cached = started.elapsed();
    let gib = measured.manifest.total_bytes as f64 / f64::from(1u32 << 30);
    println!(
        "full: {gib:.1} GiB in {full:?} = {:.2} GiB/s; cached re-verify {cached:?}",
        gib / full.as_secs_f64()
    );
}

/// The real `huggingface_hub` shared-blob layout: a snapshot file links to a
/// per-model blob that links again into the hub-wide blob store.
fn chained_cache(store: &Store) -> PathBuf {
    let hub = store.root.join("hub");
    let snapshot = hub.join("models--toy/snapshots/abc");
    std::fs::create_dir_all(&snapshot).unwrap();
    std::fs::create_dir_all(hub.join("models--toy/blobs")).unwrap();
    for (name, bytes) in FILES {
        let digest = sha(bytes);
        let shared = hub.join("blobs").join(&digest[..2]);
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join(&digest), bytes).unwrap();
        symlink(
            format!("../../blobs/{}/{digest}", &digest[..2]),
            hub.join("models--toy/blobs").join(&digest),
        )
        .unwrap();
        let link = snapshot.join(name);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        let up = "../".repeat(name.matches('/').count());
        symlink(format!("{up}../../blobs/{digest}"), &link).unwrap();
    }
    snapshot
}

// T37, ADR 0014 §7 (A5): a two-hop chain inside the store measures to the
// digest of the same bytes stored plainly.
#[test]
fn a_two_hop_hugging_face_chain_measures_like_a_plain_copy() {
    let store = Store::new();
    let snapshot = chained_cache(&store);
    let plain = Store::new();
    let copy = plain.checkpoint("toy", FILES);
    let verifier = CheckpointVerifier::in_memory();
    assert_eq!(
        verifier
            .measure(&store.root, &snapshot)
            .unwrap()
            .manifest
            .digest,
        verifier
            .measure(&plain.root, &copy)
            .unwrap()
            .manifest
            .digest,
    );
}

// T37, ADR 0014 §7 (A5): the second hop is resolved against the directory
// holding the first link's target, not against the snapshot.
#[test]
fn a_relative_second_hop_resolves_against_its_own_directory() {
    let store = Store::new();
    let snapshot = chained_cache(&store);
    // A decoy where a snapshot-relative resolver would land.
    let decoy = snapshot.join("../../blobs");
    for (_, bytes) in FILES {
        let digest = sha(bytes);
        std::fs::create_dir_all(decoy.join(&digest[..2])).unwrap();
        std::fs::write(decoy.join(&digest[..2]).join(&digest), b"decoy").unwrap();
    }
    let plain = Store::new();
    let copy = plain.checkpoint("toy", FILES);
    let verifier = CheckpointVerifier::in_memory();
    assert_eq!(
        verifier
            .measure(&store.root, &snapshot)
            .unwrap()
            .manifest
            .digest,
        verifier
            .measure(&plain.root, &copy)
            .unwrap()
            .manifest
            .digest,
    );
}

// T22, ADR 0014 §7 (A5): following chains leaves the digests of plain files
// and one-hop links exactly as they were recorded before.
#[test]
fn plain_and_one_hop_digests_are_unchanged() {
    const RECORDED: &str =
        "sha256:1d8817f424dc376b69c29adbf4ac647be44caaadada7bf52911d7884951aa5cd";
    let plain = Store::new();
    let copy = plain.checkpoint("toy", FILES);
    let linked = Store::new();
    let blobs = linked.root.join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let snapshot = linked.root.join("toy");
    for (name, bytes) in FILES {
        std::fs::write(blobs.join(sha(bytes)), bytes).unwrap();
        let link = snapshot.join(name);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(blobs.join(sha(bytes)), &link).unwrap();
    }
    let verifier = CheckpointVerifier::in_memory();
    assert_eq!(
        verifier
            .measure(&plain.root, &copy)
            .unwrap()
            .manifest
            .digest,
        RECORDED
    );
    assert_eq!(
        verifier
            .measure(&linked.root, &snapshot)
            .unwrap()
            .manifest
            .digest,
        RECORDED
    );
}

fn chain(checkpoint: &Path, links: usize) {
    std::fs::write(checkpoint.join("hop0.json"), "{}").unwrap();
    for hop in 1..=links {
        symlink(
            format!("hop{}.json", hop - 1),
            checkpoint.join(format!("hop{hop}.json")),
        )
        .unwrap();
    }
}

// T37, ADR 0014 §7 (A5): eight hops are followed; a ninth is refused.
#[test]
fn eight_hops_are_followed_and_a_ninth_is_refused() {
    for (links, ok) in [(8, true), (9, false)] {
        let store = Store::new();
        let checkpoint = store.checkpoint("toy", FILES);
        chain(&checkpoint, links);
        let result = CheckpointVerifier::in_memory().measure(&store.root, &checkpoint);
        if ok {
            assert!(result.is_ok(), "{links} links: {result:?}");
        } else {
            assert!(
                matches!(result, Err(CheckpointError::UnsafeFile)),
                "{links} links: {result:?}"
            );
        }
    }
}

// T37, ADR 0014 §7 (A5): a loop, a chain that leaves the store and a chain
// that ends at a directory are refused.
#[test]
fn chains_that_loop_escape_or_end_at_a_directory_are_refused() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "x").unwrap();
    type Case<'a> = &'a dyn Fn(&Path, &Path);
    let cases: &[Case] = &[
        &|c, _| {
            symlink("b.json", c.join("a.json")).unwrap();
            symlink("a.json", c.join("b.json")).unwrap();
        },
        &|c, _| {
            symlink(outside.path().join("secret"), c.join("out1")).unwrap();
            symlink("out1", c.join("out2")).unwrap();
        },
        &|c, s| {
            std::fs::create_dir_all(s.join("other")).unwrap();
            symlink(s.join("other"), c.join("d1")).unwrap();
            symlink("d1", c.join("d2")).unwrap();
        },
    ];
    for (index, case) in cases.iter().enumerate() {
        let store = Store::new();
        let checkpoint = store.checkpoint("toy", FILES);
        case(&checkpoint, &store.root);
        let error = CheckpointVerifier::in_memory()
            .measure(&store.root, &checkpoint)
            .unwrap_err();
        assert!(
            matches!(error, CheckpointError::UnsafeFile),
            "case {index}: {error:?}"
        );
    }
}

// ADR 0014 §5 amendment A6 (found live 2026-10-02): a draft model's weight
// files are counted with the same confined walk; none counts nothing, and a
// draft directory that escapes its approved root is refused, not counted.
#[test]
fn a_draft_models_weights_are_sized_inside_its_approved_root() {
    let store = Store::new();
    let drafter = store.checkpoint("drafter", FILES);
    let verifier = CheckpointVerifier::in_memory();
    let location = keystone_config::effective::DrafterLocation {
        root: store.root.clone(),
        path: drafter.clone(),
        outside_root_allowed: false,
    };
    assert_eq!(verifier.drafter_weights(Some(&location)).unwrap(), 11 + 12);
    assert_eq!(verifier.drafter_weights(None).unwrap(), 0);
    let outside = Store::new();
    let escaping = keystone_config::effective::DrafterLocation {
        root: outside.root.clone(),
        path: drafter.clone(),
        outside_root_allowed: false,
    };
    assert!(verifier.drafter_weights(Some(&escaping)).is_err());
    // ADR 0008 amendment 2026-10-08: a declared local drafter outside the
    // model store is sized inside its own root, as a local model would be.
    let declared = keystone_config::effective::DrafterLocation {
        outside_root_allowed: true,
        ..escaping
    };
    assert_eq!(verifier.drafter_weights(Some(&declared)).unwrap(), 11 + 12);
}

/// The manifest digest a fresh verifier measures by reading every file.
fn measured_in_full(store: &Store, checkpoint: &Path) -> String {
    let measured = CheckpointVerifier::in_memory()
        .measure(&store.root, checkpoint)
        .unwrap();
    assert!(measured.full_rehash);
    measured.manifest.digest
}

/// Files up to 5 bytes count as small here: `tokenizer.json` (2) and
/// `nested/extra.txt` (5), 7 bytes in all. The rest (61 bytes) are large.
const SMALL: u64 = 5;
const SMALL_BYTES: u64 = 7;

// T34 (ADR 0014 §7, amendment of 2026-10-08): a local checkpoint's declared
// canonical digest is trusted only when the host's policy allows it, and then
// only the small files are read. Without the policy, or for a declaration
// that is not a canonical digest, the checkpoint is measured in full.
#[test]
fn a_declared_digest_is_trusted_only_when_the_host_allows_it() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let declared = measured_in_full(&store, &checkpoint);
    let total: u64 = FILES.iter().map(|(_, bytes)| bytes.len() as u64).sum();

    let refusing = CheckpointVerifier::in_memory().with_small_file_limit(SMALL);
    let measured = refusing
        .measure_declared(&store.root, &checkpoint, Some(&declared))
        .unwrap();
    assert_eq!(measured.provenance, DigestProvenance::Measured);
    assert!(measured.full_rehash);
    assert_eq!(refusing.bytes_hashed(), total, "every file was read");

    let trusting = CheckpointVerifier::in_memory().with_small_file_limit(SMALL);
    trusting.set_declared_trust(true);
    let trusted = trusting
        .measure_declared(&store.root, &checkpoint, Some(&declared))
        .unwrap();
    assert_eq!(trusted.provenance, DigestProvenance::DeclaredTrusted);
    assert!(!trusted.full_rehash);
    assert_eq!(trusted.manifest.digest, declared);
    assert_eq!(trusted.manifest.weights_bytes, 11 + 12);
    assert_eq!(
        trusting.bytes_hashed(),
        SMALL_BYTES,
        "only small files read"
    );
    // A launch verifies it from the cache, still reading only small files.
    let launch = trusting
        .verify_declared(&store.root, &checkpoint, &declared, Some(&declared))
        .unwrap();
    assert_eq!(launch.provenance, DigestProvenance::DeclaredTrusted);
    assert_eq!(trusting.bytes_hashed(), 2 * SMALL_BYTES);
    assert_eq!(
        trusting.known_digest(&store.root, &checkpoint),
        Some(declared.clone())
    );

    // A label is not a digest: nothing to trust, so it is measured.
    let other = store.checkpoint("other", FILES);
    let labelled = trusting
        .measure_declared(&store.root, &other, Some("sha256:toy"))
        .unwrap();
    assert_eq!(labelled.provenance, DigestProvenance::Measured);
    assert!(labelled.full_rehash);

    // The host turns the policy off: the trusted digest no longer stands and
    // the checkpoint is measured in full.
    trusting.set_declared_trust(false);
    assert_eq!(trusting.known_digest(&store.root, &checkpoint), None);
    let off = trusting
        .measure_declared(&store.root, &checkpoint, Some(&declared))
        .unwrap();
    assert_eq!(off.provenance, DigestProvenance::Measured);
    assert!(off.full_rehash);
    assert_eq!(off.manifest.digest, declared);
}

// T34 (ADR 0014 §7, amendment of 2026-10-08): a trusted declaration seeds the
// stat cache, so a file changed afterwards forces a full measurement and the
// recorded digest is refused; the declaration is never trusted again for the
// changed checkpoint.
#[test]
fn a_trusted_declaration_still_catches_a_changed_file() {
    let store = Store::new();
    let checkpoint = store.checkpoint("toy", FILES);
    let declared = measured_in_full(&store, &checkpoint);
    let verifier = CheckpointVerifier::in_memory().with_small_file_limit(SMALL);
    verifier.set_declared_trust(true);
    let trusted = verifier
        .measure_declared(&store.root, &checkpoint, Some(&declared))
        .unwrap();
    assert_eq!(trusted.provenance, DigestProvenance::DeclaredTrusted);
    // Same size, modification time set back: only the change time moves.
    let shard = checkpoint.join("model-00001-of-00002.safetensors");
    let before = std::fs::metadata(&shard).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&shard, b"WEIGHTS-ONE").unwrap();
    restore_mtime(&shard, &before);
    assert_eq!(
        verifier
            .verify_declared(&store.root, &checkpoint, &declared, Some(&declared))
            .unwrap_err(),
        CheckpointError::Mismatch
    );
    let measured = verifier
        .measure_declared(&store.root, &checkpoint, Some(&declared))
        .unwrap();
    assert_eq!(measured.provenance, DigestProvenance::Measured);
    assert_ne!(measured.manifest.digest, declared);
    assert_eq!(
        measured.manifest.digest,
        measured_in_full(&store, &checkpoint)
    );
}

const INDEXED_FILES: &[(&str, u64)] = &[
    ("model-00000-of-00002.safetensors", 4_792_272_488),
    ("model-00001-of-00002.safetensors", 4_798_702_184),
    ("model-00002-of-00002.safetensors", 4_170_342_232),
    ("metal/model.bin", 13_750_886_400),
    ("original/model.safetensors", 13_761_300_984),
];

fn index_fixture(store: &Store, sparse: bool) -> PathBuf {
    let checkpoint = store.checkpoint("indexed", &[]);
    let mut map = serde_json::Map::new();
    for (i, (path, bytes)) in INDEXED_FILES.iter().enumerate() {
        let target = checkpoint.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let file = std::fs::File::create(target).unwrap();
        file.set_len(if sparse { *bytes } else { i as u64 + 1 })
            .unwrap();
        if !path.contains('/') {
            map.insert(format!("tensor.{i}"), serde_json::json!(path));
        }
    }
    std::fs::write(
        checkpoint.join("model.safetensors.index.json"),
        serde_json::to_vec(&serde_json::json!({"weight_map": map})).unwrap(),
    )
    .unwrap();
    checkpoint
}

// T14/T16 (#332): diagnostics describe the issue's layout, while every weight
// byte remains counted exactly as before this fix.
#[test]
fn indexed_alternative_formats_are_diagnostic_only() {
    let store = Store::new();
    let checkpoint = index_fixture(&store, true);
    let (size, report) = CheckpointVerifier::in_memory()
        .size_with_diagnostics(&store.root, &checkpoint)
        .unwrap();
    assert_eq!(size.weights_bytes, 41_273_504_288);
    assert_eq!(
        report,
        OtherWeightFiles {
            file_count: 2,
            total_bytes: 27_512_187_384,
            files: vec![
                OtherWeightFile {
                    path: "original/model.safetensors".into(),
                    bytes: 13_761_300_984
                },
                OtherWeightFile {
                    path: "metal/model.bin".into(),
                    bytes: 13_750_886_400
                },
            ],
        }
    );
    assert_eq!(size.file_count, 6);
    assert!(size.total_bytes > 41_273_504_288);
}

// T14/T16 (#332): no diagnostic index may change sizing or fail measurement.
#[test]
fn absent_missing_huge_and_unsafe_indexes_never_change_accounting() {
    let store = Store::new();
    let checkpoint = index_fixture(&store, false);
    let verifier = CheckpointVerifier::in_memory();
    let index = checkpoint.join("model.safetensors.index.json");
    for name in [
        "../model.safetensors",
        "/model.safetensors",
        "nested/../model.safetensors",
        r"..\model.safetensors",
    ] {
        std::fs::write(
            &index,
            serde_json::json!({"weight_map":{"tensor":name}}).to_string(),
        )
        .unwrap();
        let (measured, report) = verifier
            .measure_declared_with_diagnostics(&store.root, &checkpoint, None)
            .unwrap();
        assert_eq!(measured.manifest.weights_bytes, 15);
        assert_eq!(report, OtherWeightFiles::default());
    }
    std::fs::write(&index, r#"{"weight_map":{"tensor":"missing.safetensors"}}"#).unwrap();
    let (missing, missing_report) = verifier
        .size_with_diagnostics(&store.root, &checkpoint)
        .unwrap();
    assert_eq!(missing.weights_bytes, 15);
    assert_eq!(missing_report.file_count, 5);
    std::fs::File::create(&index)
        .unwrap()
        .set_len(MAX_INDEX_BYTES + 1)
        .unwrap();
    let (huge, huge_report) = verifier
        .size_with_diagnostics(&store.root, &checkpoint)
        .unwrap();
    assert_eq!(huge.weights_bytes, 15);
    assert_eq!(huge_report, OtherWeightFiles::default());
    std::fs::remove_file(&index).unwrap();
    let (absent, absent_report) = verifier
        .measure_declared_with_diagnostics(&store.root, &checkpoint, None)
        .unwrap();
    assert_eq!(absent.manifest.weights_bytes, 15);
    assert_eq!(absent_report, OtherWeightFiles::default());
}

// T14/T34 (#332): auxiliary, consolidated and drafter weights are never
// excluded, and the digest still covers the whole tree.
#[test]
fn diagnostic_index_does_not_change_manifest_or_drafter_weights() {
    let store = Store::new();
    let checkpoint = index_fixture(&store, false);
    std::fs::write(checkpoint.join("mtp.safetensors"), b"mtp").unwrap();
    std::fs::write(checkpoint.join("consolidated.safetensors"), b"other").unwrap();
    let verifier = CheckpointVerifier::in_memory();
    let (first, report) = verifier
        .measure_declared_with_diagnostics(&store.root, &checkpoint, None)
        .unwrap();
    assert_eq!(first.manifest.weights_bytes, 23);
    assert_eq!(report.file_count, 4);
    assert_eq!(
        CheckpointManifest::from_entries(first.manifest.entries.clone())
            .unwrap()
            .digest,
        first.manifest.digest
    );
    let again = verifier.measure(&store.root, &checkpoint).unwrap();
    assert_eq!(again.manifest, first.manifest);
    let drafter = keystone_config::effective::DrafterLocation {
        root: store.root.clone(),
        path: checkpoint,
        outside_root_allowed: false,
    };
    assert_eq!(verifier.drafter_weights(Some(&drafter)).unwrap(), 23);
}

// T14/T16 (#332): large lists and unsafe display names cannot make diagnostic
// evidence unbounded or reject an otherwise valid checkpoint.
#[test]
fn outside_index_summary_keeps_three_largest_safe_relative_paths() {
    let store = Store::new();
    let checkpoint = store.checkpoint(
        "bounded",
        &[
            ("model.safetensors", b"root"),
            (
                "model.safetensors.index.json",
                br#"{"weight_map":{"tensor":"model.safetensors"}}"#,
            ),
        ],
    );
    for i in 1..=8 {
        std::fs::write(checkpoint.join(format!("copy{i}.bin")), vec![0; i]).unwrap();
    }
    std::fs::write(checkpoint.join("control\t.bin"), b"tab").unwrap();
    std::fs::write(checkpoint.join("override\u{202e}.bin"), b"bad").unwrap();
    std::fs::write(checkpoint.join(r"back\slash.bin"), b"bad").unwrap();
    let long = checkpoint
        .join("a".repeat(128))
        .join(format!("{}.bin", "b".repeat(128)));
    std::fs::create_dir_all(long.parent().unwrap()).unwrap();
    std::fs::write(long, b"bad").unwrap();
    let (measured, report) = CheckpointVerifier::in_memory()
        .measure_declared_with_diagnostics(&store.root, &checkpoint, None)
        .unwrap();
    assert_eq!(measured.manifest.weights_bytes, 52);
    assert_eq!(report.file_count, 12);
    assert_eq!(report.total_bytes, 48);
    assert_eq!(
        report
            .files
            .iter()
            .map(|file| file.bytes)
            .collect::<Vec<_>>(),
        vec![8, 7, 6]
    );
    assert!(report.files.iter().all(
        |file| !Path::new(&file.path).is_absolute() && !file.path.chars().any(char::is_control)
    ));
    assert!(serde_json::to_string(&report).unwrap().len() <= 4096);
}

// T14/T16 (#332): malformed values do not reject sizing.
#[test]
fn malformed_indexes_do_not_reject_sizing() {
    let store = Store::new();
    let checkpoint = index_fixture(&store, false);
    for invalid in [
        "not json",
        r#"{"weight_map":{}}"#,
        r#"{"weight_map":{"tensor":1}}"#,
        r#"{"weight_map":{"tensor":"not-weights.txt"}}"#,
    ] {
        std::fs::write(checkpoint.join("model.safetensors.index.json"), invalid).unwrap();
        let (size, report) = CheckpointVerifier::in_memory()
            .size_with_diagnostics(&store.root, &checkpoint)
            .unwrap();
        assert_eq!(size.weights_bytes, 15);
        assert_eq!(report, OtherWeightFiles::default());
    }
}

// T14/T16 (#332): large tensor maps retain unique values, not tensor keys.
#[test]
fn indexes_larger_than_one_mib_keep_only_unique_shard_names() {
    use std::io::Write;
    let store = Store::new();
    let checkpoint = index_fixture(&store, false);
    let index = checkpoint.join("model.safetensors.index.json");
    let mut writer = std::io::BufWriter::new(std::fs::File::create(&index).unwrap());
    writer
        .write_all(br#"{"weight_map":{"first":"model-00000-of-00002.safetensors""#)
        .unwrap();
    let suffix = "x".repeat(512);
    for i in 0..4096 {
        write!(
            writer,
            r#","tensor{i}{suffix}":"model-00000-of-00002.safetensors""#
        )
        .unwrap();
    }
    writer.write_all(b"}}").unwrap();
    writer.flush().unwrap();
    assert!(std::fs::metadata(index).unwrap().len() > 1 << 20);
    let opened = open_checkpoint(&store.root, &checkpoint, Confinement::OwnRootOutside).unwrap();
    let walked = walk(&opened).unwrap();
    assert_eq!(parse_root_index(&walked).unwrap().shards.len(), 1);
    assert_eq!(
        CheckpointVerifier::in_memory()
            .size(&store.root, &checkpoint)
            .unwrap()
            .weights_bytes,
        15
    );
}

// T14/T16 (#332): a linked index is read only through its confined target.
#[test]
fn a_confined_linked_index_produces_optional_diagnostics() {
    let store = Store::new();
    let checkpoint = store.checkpoint(
        "linked",
        &[("model.safetensors", b"root"), ("copy.bin", b"copy")],
    );
    std::fs::write(
        store.root.join("index.json"),
        br#"{"weight_map":{"tensor":"model.safetensors"}}"#,
    )
    .unwrap();
    symlink(
        "../index.json",
        checkpoint.join("model.safetensors.index.json"),
    )
    .unwrap();
    let (size, report) = CheckpointVerifier::in_memory()
        .size_with_diagnostics(&store.root, &checkpoint)
        .unwrap();
    assert_eq!(size.weights_bytes, 8);
    assert_eq!(report.file_count, 1);
}

// T14/T16 (#332): notices identify their deployment and whole-source scope.
#[test]
fn sizing_notice_labels_the_whole_source_and_deployment() {
    let report = OtherWeightFiles {
        file_count: 2,
        total_bytes: 40,
        files: Vec::new(),
    };
    let line = weight_sizing_notice("example", 90, &report);
    assert_eq!(line, "Checkpoint sizing for example: 90 counted checkpoint/drafter weight bytes; whole source outside root index: 2 files (40 bytes)");
    assert!(!line.contains('\n'));
    assert!(line.len() < 256);
}

fn fake_safetensors(tensors: &[&str], with_metadata: bool) -> Vec<u8> {
    let mut header = serde_json::Map::new();
    if with_metadata {
        header.insert("__metadata__".into(), serde_json::json!({"format": "pt"}));
    }
    let mut offset = 0usize;
    for name in tensors {
        header.insert(
            (*name).into(),
            serde_json::json!({
                "dtype": "F16",
                "shape": [2],
                "data_offsets": [offset, offset + 4],
            }),
        );
        offset += 4;
    }
    let header_bytes = serde_json::to_vec(&header).unwrap();
    let mut out = Vec::with_capacity(8 + header_bytes.len() + offset);
    out.extend_from_slice(&(header_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&header_bytes);
    out.resize(out.len() + offset, 0u8);
    out
}

#[test]
fn narrowing_excludes_proven_copy_and_preserves_digest_and_total_bytes() {
    let store = Store::new();
    let checkpoint = store.root.join("proven-copy");
    std::fs::create_dir_all(checkpoint.join("original")).unwrap();
    let shard = fake_safetensors(&["model.embed.weight", "model.norm.weight"], true);
    let copy = fake_safetensors(&["model.embed.weight", "model.norm.weight"], true);
    let index = serde_json::json!({
        "weight_map": {
            "model.embed.weight": "model-00001-of-00001.safetensors",
            "model.norm.weight": "model-00001-of-00001.safetensors"
        }
    })
    .to_string();
    std::fs::write(checkpoint.join("model.safetensors.index.json"), &index).unwrap();
    std::fs::write(checkpoint.join("model-00001-of-00001.safetensors"), &shard).unwrap();
    std::fs::write(checkpoint.join("original/model.safetensors"), &copy).unwrap();

    let verifier = CheckpointVerifier::in_memory();
    let (full, _) = verifier
        .measure_declared_with_narrowing(&store.root, &checkpoint, None, false)
        .unwrap();
    let (narrowed, diag) = verifier
        .measure_declared_with_narrowing(&store.root, &checkpoint, None, true)
        .unwrap();

    // Digest and total disk accounting are unchanged.
    assert_eq!(narrowed.manifest.digest, full.manifest.digest);
    assert_eq!(narrowed.manifest.total_bytes, full.manifest.total_bytes);
    assert_eq!(narrowed.manifest.entries.len(), full.manifest.entries.len());

    // Proven copy is excluded from loader weight bytes and surfaced in excluded_weight_files.
    assert_eq!(
        full.manifest.weights_bytes,
        (shard.len() + copy.len()) as i64
    );
    assert_eq!(narrowed.manifest.weights_bytes, shard.len() as i64);
    assert_eq!(diag.excluded_weight_files.file_count, 1);
    assert_eq!(diag.excluded_weight_files.total_bytes, copy.len() as u64);
    assert_eq!(
        diag.excluded_weight_files.files,
        vec![OtherWeightFile {
            path: "original/model.safetensors".into(),
            bytes: copy.len() as u64,
        }]
    );
    assert_eq!(diag.other_weight_files.file_count, 0);

    // Size-only path agrees with measure path.
    let (sized, size_diag) = verifier
        .size_with_narrowing(&store.root, &checkpoint, true)
        .unwrap();
    assert_eq!(sized.weights_bytes, shard.len() as i64);
    assert_eq!(sized.total_bytes, full.manifest.total_bytes);
    assert_eq!(size_diag.excluded_weight_files, diag.excluded_weight_files);
}

// Issue #332: the proof is by tensor name, dtype and shape, not by bytes. A
// file outside the index whose tensors the index names with the same dtype
// and shape is excluded even when its payload differs from the indexed
// shard's: the loader follows the index, so the file is not loaded either
// way. This pins that limit of the rule.
#[test]
fn narrowing_excludes_a_file_with_indexed_names_and_a_different_payload() {
    let store = Store::new();
    let checkpoint = store.root.join("same-names-other-bytes");
    std::fs::create_dir_all(checkpoint.join("original")).unwrap();
    let shard = fake_safetensors(&["model.embed.weight", "model.norm.weight"], false);
    let mut other = shard.clone();
    let payload = other.len() - 8;
    other[payload..].fill(0xff);
    assert_ne!(other, shard);
    let index = serde_json::json!({
        "weight_map": {
            "model.embed.weight": "model-00001-of-00001.safetensors",
            "model.norm.weight": "model-00001-of-00001.safetensors"
        }
    })
    .to_string();
    std::fs::write(checkpoint.join("model.safetensors.index.json"), &index).unwrap();
    std::fs::write(checkpoint.join("model-00001-of-00001.safetensors"), &shard).unwrap();
    std::fs::write(checkpoint.join("original/model.safetensors"), &other).unwrap();

    let (size, diag) = CheckpointVerifier::in_memory()
        .size_with_narrowing(&store.root, &checkpoint, true)
        .unwrap();
    assert_eq!(size.weights_bytes, shard.len() as i64);
    assert_eq!(diag.excluded_weight_files.file_count, 1);
    assert_eq!(diag.excluded_weight_files.total_bytes, other.len() as u64);
}

/// A safetensors file with one tensor of the given dtype and shape.
fn one_tensor_safetensors(name: &str, dtype: &str, shape: &[u64]) -> Vec<u8> {
    let header = serde_json::to_vec(&serde_json::json!({
        name: {"dtype": dtype, "shape": shape, "data_offsets": [0, 4]}
    }))
    .unwrap();
    let mut out = (header.len() as u64).to_le_bytes().to_vec();
    out.extend_from_slice(&header);
    out.extend_from_slice(&[0u8; 4]);
    out
}

// Issue #332 (owner decision 2026-12-07): a file whose tensor has the indexed
// name and another dtype or shape is not a proven copy, and neither is any
// file when the indexed shard's own header cannot be read.
#[test]
fn narrowing_counts_a_file_whose_dtype_or_shape_differs_from_the_indexed_shard() {
    let name = "model.embed.weight";
    let index = serde_json::json!({
        "weight_map": {name: "model-00001-of-00001.safetensors"}
    })
    .to_string();
    let shard = one_tensor_safetensors(name, "F16", &[2]);
    for (case, shard, other, excluded) in [
        (
            "same",
            shard.clone(),
            one_tensor_safetensors(name, "F16", &[2]),
            1,
        ),
        (
            "dtype",
            shard.clone(),
            one_tensor_safetensors(name, "F32", &[2]),
            0,
        ),
        (
            "shape",
            shard.clone(),
            one_tensor_safetensors(name, "F16", &[1, 2]),
            0,
        ),
        (
            "unreadable-shard",
            vec![7u8; 64],
            one_tensor_safetensors(name, "F16", &[2]),
            0,
        ),
    ] {
        let store = Store::new();
        let checkpoint = store.root.join(case);
        std::fs::create_dir_all(checkpoint.join("original")).unwrap();
        std::fs::write(checkpoint.join("model.safetensors.index.json"), &index).unwrap();
        std::fs::write(checkpoint.join("model-00001-of-00001.safetensors"), &shard).unwrap();
        std::fs::write(checkpoint.join("original/model.safetensors"), &other).unwrap();
        let (size, diag) = CheckpointVerifier::in_memory()
            .size_with_narrowing(&store.root, &checkpoint, true)
            .unwrap();
        assert_eq!(diag.excluded_weight_files.file_count, excluded, "{case}");
        let counted = if excluded == 1 {
            shard.len()
        } else {
            shard.len() + other.len()
        };
        assert_eq!(size.weights_bytes, counted as i64, "{case}");
    }
}

// Issue #332: a tensor's descriptor comes from the shard the index assigns it
// to. When that shard is absent, another indexed shard holding a tensor of
// the same name does not stand in for it.
#[test]
fn narrowing_takes_a_tensors_descriptor_from_its_assigned_shard_only() {
    let store = Store::new();
    let checkpoint = store.root.join("assigned-shard-missing");
    std::fs::create_dir_all(checkpoint.join("original")).unwrap();
    let index = serde_json::json!({
        "weight_map": {
            "x": "model-00001-of-00002.safetensors",
            "y": "model-00002-of-00002.safetensors"
        }
    })
    .to_string();
    // The second shard also holds a tensor named `x`; the first is missing.
    let second = fake_safetensors(&["x", "y"], false);
    let other = fake_safetensors(&["x"], false);
    std::fs::write(checkpoint.join("model.safetensors.index.json"), &index).unwrap();
    std::fs::write(checkpoint.join("model-00002-of-00002.safetensors"), &second).unwrap();
    std::fs::write(checkpoint.join("original/model.safetensors"), &other).unwrap();

    let (size, diag) = CheckpointVerifier::in_memory()
        .size_with_narrowing(&store.root, &checkpoint, true)
        .unwrap();
    assert_eq!(diag.excluded_weight_files.file_count, 0);
    assert_eq!(size.weights_bytes, (second.len() + other.len()) as i64);
}

// Issue #332: the headers one sizing reads to prove copies share a byte
// budget (64 KiB under test). Two indexed shards whose headers together
// exceed it describe nothing, so a file that would otherwise be a proven
// copy stays counted; with headers inside the budget it is excluded.
#[test]
fn narrowing_proves_nothing_once_the_header_budget_is_spent() {
    let padded = |name: &str, padding: usize| {
        let header = serde_json::to_vec(&serde_json::json!({
            "__metadata__": {"padding": "p".repeat(padding)},
            name: {"dtype": "F16", "shape": [2], "data_offsets": [0, 4]}
        }))
        .unwrap();
        let mut out = (header.len() as u64).to_le_bytes().to_vec();
        out.extend_from_slice(&header);
        out.extend_from_slice(&[0u8; 4]);
        out
    };
    let index = serde_json::json!({
        "weight_map": {
            "x": "model-00001-of-00002.safetensors",
            "y": "model-00002-of-00002.safetensors"
        }
    })
    .to_string();
    for (case, padding, excluded) in [("within", 1 << 10, 1), ("spent", 40 << 10, 0)] {
        let store = Store::new();
        let checkpoint = store.root.join(case);
        std::fs::create_dir_all(checkpoint.join("original")).unwrap();
        let first = padded("x", padding);
        let second = padded("y", padding);
        let other = one_tensor_safetensors("x", "F16", &[2]);
        std::fs::write(checkpoint.join("model.safetensors.index.json"), &index).unwrap();
        std::fs::write(checkpoint.join("model-00001-of-00002.safetensors"), &first).unwrap();
        std::fs::write(checkpoint.join("model-00002-of-00002.safetensors"), &second).unwrap();
        std::fs::write(checkpoint.join("original/model.safetensors"), &other).unwrap();
        let (size, diag) = CheckpointVerifier::in_memory()
            .size_with_narrowing(&store.root, &checkpoint, true)
            .unwrap();
        assert_eq!(diag.excluded_weight_files.file_count, excluded, "{case}");
        let counted = first.len() + second.len() + if excluded == 1 { 0 } else { other.len() };
        assert_eq!(size.weights_bytes, counted as i64, "{case}");
    }
}

#[test]
fn narrowing_keeps_mtp_and_unprovable_files_counted() {
    let store = Store::new();
    let checkpoint = store.root.join("mtp-and-bin");
    std::fs::create_dir_all(checkpoint.join("metal")).unwrap();
    let shard = fake_safetensors(&["model.embed.weight"], false);
    let mtp = fake_safetensors(&["mtp.layers.0.weight"], false);
    let bin = vec![1u8; 64];
    let index = serde_json::json!({
        "weight_map": {
            "model.embed.weight": "model-00001-of-00001.safetensors"
        }
    })
    .to_string();
    std::fs::write(checkpoint.join("model.safetensors.index.json"), &index).unwrap();
    std::fs::write(checkpoint.join("model-00001-of-00001.safetensors"), &shard).unwrap();
    std::fs::write(checkpoint.join("mtp.safetensors"), &mtp).unwrap();
    std::fs::write(checkpoint.join("metal/model.bin"), &bin).unwrap();

    let (size, diag) = CheckpointVerifier::in_memory()
        .size_with_narrowing(&store.root, &checkpoint, true)
        .unwrap();
    assert_eq!(
        size.weights_bytes,
        (shard.len() + mtp.len() + bin.len()) as i64
    );
    assert_eq!(diag.excluded_weight_files.file_count, 0);
    assert_eq!(diag.other_weight_files.file_count, 2);
}

#[test]
fn narrowing_is_disabled_when_consolidated_file_is_present() {
    let store = Store::new();
    let checkpoint = store.root.join("consolidated-present");
    std::fs::create_dir_all(checkpoint.join("original")).unwrap();
    let shard = fake_safetensors(&["model.embed.weight"], false);
    let copy = fake_safetensors(&["model.embed.weight"], false);
    let consolidated = fake_safetensors(&["model.embed.weight"], false);
    let index = serde_json::json!({
        "weight_map": {
            "model.embed.weight": "model-00001-of-00001.safetensors"
        }
    })
    .to_string();
    std::fs::write(checkpoint.join("model.safetensors.index.json"), &index).unwrap();
    std::fs::write(checkpoint.join("model-00001-of-00001.safetensors"), &shard).unwrap();
    std::fs::write(checkpoint.join("original/model.safetensors"), &copy).unwrap();
    std::fs::write(
        checkpoint.join("consolidated.00.safetensors"),
        &consolidated,
    )
    .unwrap();

    let (size, diag) = CheckpointVerifier::in_memory()
        .size_with_narrowing(&store.root, &checkpoint, true)
        .unwrap();
    assert_eq!(
        size.weights_bytes,
        (shard.len() + copy.len() + consolidated.len()) as i64
    );
    assert_eq!(diag.excluded_weight_files.file_count, 0);
    assert_eq!(diag.other_weight_files.file_count, 2);
}

#[test]
fn narrowing_fails_closed_on_corrupt_truncated_and_empty_tensor_headers() {
    let store = Store::new();
    let checkpoint = store.root.join("malformed-headers");
    std::fs::create_dir_all(checkpoint.join("bad")).unwrap();
    let shard = fake_safetensors(&["model.embed.weight"], false);
    let empty_tensors = fake_safetensors(&[], true);
    let truncated = 100u64.to_le_bytes().to_vec(); // claims 100-byte header, has 0
    let corrupt_json = {
        let bad = b"{not valid json";
        let mut v = (bad.len() as u64).to_le_bytes().to_vec();
        v.extend_from_slice(bad);
        v
    };
    let index = serde_json::json!({
        "weight_map": {
            "model.embed.weight": "model-00001-of-00001.safetensors"
        }
    })
    .to_string();
    std::fs::write(checkpoint.join("model.safetensors.index.json"), &index).unwrap();
    std::fs::write(checkpoint.join("model-00001-of-00001.safetensors"), &shard).unwrap();
    std::fs::write(checkpoint.join("bad/empty.safetensors"), &empty_tensors).unwrap();
    std::fs::write(checkpoint.join("bad/truncated.safetensors"), &truncated).unwrap();
    std::fs::write(checkpoint.join("bad/corrupt.safetensors"), &corrupt_json).unwrap();

    let (size, diag) = CheckpointVerifier::in_memory()
        .size_with_narrowing(&store.root, &checkpoint, true)
        .unwrap();
    assert_eq!(
        size.weights_bytes,
        (shard.len() + empty_tensors.len() + truncated.len() + corrupt_json.len()) as i64
    );
    assert_eq!(diag.excluded_weight_files.file_count, 0);
    assert_eq!(diag.other_weight_files.file_count, 3);
}
