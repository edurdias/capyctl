//! ADR 0014 §7 (WE3): checkpoint identity, measured on the host that holds it.
//!
//! The checkpoint digest is `sha256:` over a canonical manifest: every regular
//! file under the checkpoint directory, sorted by relative path, each with its
//! size and SHA-256. It is host independent: modification times, inode numbers
//! and the store's own location never enter it, so two hosts holding the same
//! bytes compute the same digest.
//!
//! Owner decision Q9 (2026-09-22): a checkpoint is hashed in full on its first
//! placement on a host and whenever any file's stat identity changes; every
//! launch and wake re-checks the stat identity of every file and rehashes the
//! small files (configuration, tokenizer, index). The stat identity here is
//! device, inode, size, modification time and change time: change time is
//! stricter than Q9's size, mtime and inode, and catches content rewritten in
//! place with its modification time set back.
//!
//! Every path is opened through descriptors (the retired
//! `runtime/checkpoint_preflight.py` open chain, ported): the model store and
//! checkpoint are canonicalized once, containment is checked on that text, and
//! from then on every component is opened with `O_NOFOLLOW` relative to its
//! already-open parent, so no component is re-resolved between check and hash.
//! A component swapped for a symbolic link afterwards fails closed.
//!
//! Symbolic links: a link to a regular file is followed only when its target
//! resolves inside the host's model store (the Hugging Face snapshot layout,
//! `snapshots/<rev>/<file> -> ../../blobs/<hash>`); it enters the manifest
//! under the link's own path with the target's bytes. A link that escapes the
//! store, a link to a directory and a link to a link are refused.
//!
//! Names starting with `.` are not part of a checkpoint: they are tool
//! metadata (`.cache/huggingface/`, `.gitattributes`, lock files) that differ
//! between downloads of the same bytes, and no engine loads weights from them.
//!
//! Open issue (ADR 0014 §7, 3): a file can still change between this check and
//! the engine's read. The mitigation is a model store other users cannot write.
//!
//! ADR 0014 §7 (amendment of 2026-10-08): two first placements need no second
//! full read. A checkpoint Keystone downloaded itself had every file verified
//! against its pin as it was written (`crate::sources`); while every file still
//! has the stat identity it had then, the manifest is built from those
//! verified hashes ([`DigestProvenance::Fetched`]): the same canonical
//! encoding, so the same digest a full read gives. And a host whose policy
//! allows it ([`CheckpointVerifier::set_declared_trust`]) takes a local
//! checkpoint's declared canonical digest the first time it sees that
//! checkpoint, reading only the small files
//! ([`DigestProvenance::DeclaredTrusted`]). Either way the stat cache is seeded,
//! so any later change of a file's stat identity forces a full rehash, and a
//! trusted declaration is trusted only once: never again after a change, and
//! never once the policy is off.

use keystone_config::effective::DigestProvenance;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    io::Read,
    mem::MaybeUninit,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

/// Domain separation for the canonical manifest encoding.
pub const MANIFEST_DOMAIN: &[u8] = b"keystone/checkpoint-manifest/v1\n";
/// Files up to this size are rehashed on every launch and wake even when their
/// stat identity is unchanged (configuration, tokenizer, index files).
pub const SMALL_FILE_LIMIT: u64 = 64 << 20;
/// Bounds on one checkpoint: files, directories held open, depth and path
/// length. A checkpoint beyond them is refused rather than partially measured.
pub const MAX_FILES: usize = 65_536;
const MAX_DIRECTORIES: usize = 1_024;
/// ADR 0014 §7 (A5): the longest link chain a checkpoint file may use.
const MAX_LINK_HOPS: usize = 8;
const MAX_DEPTH: usize = 16;
const MAX_PATH_BYTES: usize = 4_096;
/// Hashing runs on at most this many threads (one file per thread at a time).
const MAX_WORKERS: usize = 8;
const CHUNK: usize = 1 << 20;
/// File suffixes whose sizes count as weights for ADR 0014 §5.
const WEIGHT_SUFFIXES: &[&str] = &[".safetensors", ".bin", ".pt", ".pth", ".gguf"];
const CACHE_VERSION: u32 = 1;

/// A closed failure category. It never carries a path, file name or OS text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointError {
    /// The model store or checkpoint path is not an absolute directory, or
    /// one outside the model store sits in a directory other users may write.
    #[error("invalid_root")]
    InvalidRoot,
    /// A file that is not regular, a link that escapes the store or names a
    /// directory, or a name the manifest cannot encode.
    #[error("unsafe_file")]
    UnsafeFile,
    /// The checkpoint exceeds the file, directory, depth or path bounds.
    #[error("too_large")]
    TooLarge,
    /// A file changed while it was being measured.
    #[error("changed")]
    Changed,
    /// The measured digest is not the expected one.
    #[error("mismatch")]
    Mismatch,
    #[error("io_error")]
    Io,
}

impl CheckpointError {
    /// The closed wire category (`reason` of the DigestCheckpoint result).
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidRoot => "invalid_root",
            Self::UnsafeFile => "unsafe_file",
            Self::TooLarge => "too_large",
            Self::Changed => "changed",
            Self::Mismatch => "mismatch",
            Self::Io => "io_error",
        }
    }
}

fn os_error(error: std::io::Error) -> CheckpointError {
    match error.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR | libc::ENXIO) => CheckpointError::UnsafeFile,
        Some(libc::ENOENT) => CheckpointError::Changed,
        _ => CheckpointError::Io,
    }
}

/// One file's stat identity. Any difference forces a full rehash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

impl FileIdentity {
    #[allow(clippy::unnecessary_cast)]
    fn of(st: &libc::stat) -> Self {
        Self {
            device: st.st_dev as u64,
            inode: st.st_ino as u64,
            size: st.st_size.max(0) as u64,
            mtime_sec: st.st_mtime as i64,
            mtime_nsec: st.st_mtime_nsec as i64,
            ctime_sec: st.st_ctime as i64,
            ctime_nsec: st.st_ctime_nsec as i64,
        }
    }

    /// The same identity from a file's metadata (`lstat`), as the source
    /// store records each file it verified.
    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime_sec: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        }
    }
}

/// One manifest line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// Relative path with `/` separators, as UTF-8.
    pub path: String,
    pub size: u64,
    /// Lowercase hexadecimal SHA-256 of the file's bytes. `None` only in a
    /// trusted declaration's manifest, for a file larger than
    /// [`SMALL_FILE_LIMIT`] that was not read.
    pub sha256: Option<String>,
}

/// A measured checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointManifest {
    pub entries: Vec<ManifestEntry>,
    /// `sha256:<64 hex>` over the canonical encoding (or, for a trusted
    /// declaration, the declared digest).
    pub digest: String,
    /// ADR 0014 §5: the sum of the weight files' sizes.
    pub weights_bytes: i64,
    pub total_bytes: u64,
}

impl CheckpointManifest {
    /// Build the manifest (and its digest) from entries in any order. Every
    /// entry must carry its hash.
    pub fn from_entries(mut entries: Vec<ManifestEntry>) -> Result<Self, CheckpointError> {
        sort_unique(&mut entries)?;
        let mut digest = Sha256::new();
        digest.update(MANIFEST_DOMAIN);
        for entry in &entries {
            let sha256 = entry.sha256.as_deref().unwrap_or_default();
            if sha256.len() != 64
                || !sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(CheckpointError::UnsafeFile);
            }
            digest.update(entry.path.as_bytes());
            digest.update([0]);
            digest.update(entry.size.to_string().as_bytes());
            digest.update([0]);
            digest.update(sha256.as_bytes());
            digest.update(b"\n");
        }
        let (weights_bytes, total_bytes) = totals(&entries)?;
        Ok(Self {
            digest: format!(
                "{}{}",
                keystone_config::effective::CHECKPOINT_DIGEST_PREFIX,
                hex::encode(digest.finalize())
            ),
            entries,
            weights_bytes,
            total_bytes,
        })
    }

    /// ADR 0014 §7 (amendment of 2026-10-08): a trusted declaration's
    /// manifest. The digest is the declared one, never computed; the sizes
    /// are the walked files' own, so the weights are what a measurement
    /// would count.
    fn declared(digest: &str, mut entries: Vec<ManifestEntry>) -> Result<Self, CheckpointError> {
        if !keystone_config::effective::is_checkpoint_digest(digest) {
            return Err(CheckpointError::Mismatch);
        }
        sort_unique(&mut entries)?;
        let (weights_bytes, total_bytes) = totals(&entries)?;
        Ok(Self {
            digest: digest.to_owned(),
            entries,
            weights_bytes,
            total_bytes,
        })
    }
}

/// Sort entries by path bytes; a duplicate or unencodable path is unsafe.
fn sort_unique(entries: &mut [ManifestEntry]) -> Result<(), CheckpointError> {
    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    if entries.windows(2).any(|w| w[0].path == w[1].path)
        || entries.iter().any(|entry| !encodable(&entry.path))
    {
        return Err(CheckpointError::UnsafeFile);
    }
    Ok(())
}

/// ADR 0014 §5: the weight files' sizes, and all files' sizes.
fn totals(entries: &[ManifestEntry]) -> Result<(i64, u64), CheckpointError> {
    let mut weights: i64 = 0;
    let mut total: u64 = 0;
    for entry in entries {
        total = total
            .checked_add(entry.size)
            .ok_or(CheckpointError::TooLarge)?;
        if is_weight(&entry.path) {
            weights = i64::try_from(entry.size)
                .ok()
                .and_then(|size| weights.checked_add(size))
                .ok_or(CheckpointError::TooLarge)?;
        }
    }
    Ok((weights, total))
}

fn encodable(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && !path.bytes().any(|b| b == b'\n' || b == 0)
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

pub(crate) fn is_weight(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    WEIGHT_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

/// SPEC §8.2 (#332): bounded, optional diagnostics; never an admission input.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtherWeightFiles {
    pub file_count: u64,
    pub total_bytes: u64,
    pub files: Vec<OtherWeightFile>,
}

/// #332: proven exact-copy safetensors files excluded from loader weight sizing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedWeightFiles {
    pub file_count: u64,
    pub total_bytes: u64,
    pub files: Vec<OtherWeightFile>,
}

/// Combined sizing diagnostics for a checkpoint (#332).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SizingDiagnostics {
    pub other_weight_files: OtherWeightFiles,
    pub excluded_weight_files: ExcludedWeightFiles,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtherWeightFile {
    pub path: String,
    pub bytes: u64,
}

/// Log only when sizing evidence is produced, not when a launch is verified.
pub fn log_weight_sizing(deployment: &str, weights_bytes: i64, files: &OtherWeightFiles) {
    keystone_domain::role_log::notice(
        keystone_domain::role_log::Level::Notice,
        &weight_sizing_notice(deployment, weights_bytes, files),
    );
}

fn weight_sizing_notice(deployment: &str, weights_bytes: i64, files: &OtherWeightFiles) -> String {
    if files.file_count == 0 {
        format!("Checkpoint sizing for {deployment}: {weights_bytes} counted checkpoint/drafter weight bytes")
    } else {
        format!(
            "Checkpoint sizing for {deployment}: {weights_bytes} counted checkpoint/drafter weight bytes; whole source outside root index: {} files ({} bytes)",
            files.file_count, files.total_bytes,
        )
    }
}

/// A checkpoint sized without hashing (`CheckpointVerifier::size`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointSize {
    /// ADR 0014 §5: the sum of the weight files' sizes, as a manifest counts it.
    pub weights_bytes: i64,
    pub file_count: u64,
    pub total_bytes: u64,
}

/// The result of one verification: the manifest, whether every file had to
/// be hashed (first placement on this host, or a changed file), and where its
/// file hashes came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verification {
    pub manifest: CheckpointManifest,
    pub full_rehash: bool,
    pub provenance: DigestProvenance,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedFile {
    path: String,
    identity: FileIdentity,
    /// `None` only in a trusted declaration's record, for a file larger than
    /// [`SMALL_FILE_LIMIT`] that was never read.
    sha256: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CacheRecord {
    version: u32,
    store: String,
    checkpoint: String,
    root: (u64, u64),
    files: Vec<CachedFile>,
    /// Where the hashes came from; a record written before provenance
    /// existed was measured.
    #[serde(default)]
    provenance: DigestProvenance,
    /// The trusted declaration ([`DigestProvenance::DeclaredTrusted`] only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    declared: Option<String>,
}

/// The largest cache record read back (a manifest of many files is small).
const MAX_CACHE_RECORD_BYTES: u64 = 64 << 20;

/// Measures and verifies checkpoints, keeping a per-host cache of each file's
/// stat identity and hash. The cache lives in the host's private state
/// directory; without one it is kept in memory only, so the first placement
/// after a restart hashes in full.
pub struct CheckpointVerifier {
    cache_dir: Option<PathBuf>,
    memory: Mutex<BTreeMap<String, CacheRecord>>,
    /// Serializes measurements of the same checkpoint so a concurrent second
    /// caller reuses the first one's full hash.
    locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    /// ADR 0014 §7 (amendment of 2026-10-08): the host's
    /// `checkpoints.trust_declared_digest`. Off unless the host turns it on.
    trust_declared: AtomicBool,
    /// Every byte this verifier has hashed, for tests counting reads.
    hashed: AtomicU64,
    /// Files up to this size are rehashed on every reuse
    /// ([`SMALL_FILE_LIMIT`]; tests lower it to tell small from large files
    /// without writing 64 MiB).
    small_file_limit: u64,
}

impl CheckpointVerifier {
    /// A verifier whose cache persists under `cache_dir` (created private).
    pub fn with_cache_dir(cache_dir: PathBuf) -> Self {
        Self {
            cache_dir: Some(cache_dir),
            ..Self::in_memory()
        }
    }

    /// A verifier with an in-memory cache only.
    pub fn in_memory() -> Self {
        Self {
            cache_dir: None,
            memory: Mutex::default(),
            locks: Mutex::default(),
            trust_declared: AtomicBool::new(false),
            hashed: AtomicU64::new(0),
            small_file_limit: SMALL_FILE_LIMIT,
        }
    }

    /// ADR 0014 §7 (amendment of 2026-10-08): apply the host's policy on
    /// declared digests (`checkpoints.trust_declared_digest`). When on, a
    /// local checkpoint's declared canonical digest is taken the first time
    /// this host sees the checkpoint, without reading its large files; when
    /// off (the default), every declaration is only an expectation and a
    /// digest trusted earlier is measured in full again.
    pub fn set_declared_trust(&self, allowed: bool) {
        self.trust_declared.store(allowed, Ordering::Release);
    }

    /// Whether this host's policy allows trusting declared digests.
    pub fn trusts_declared(&self) -> bool {
        self.trust_declared.load(Ordering::Acquire)
    }

    /// The bytes this verifier has read to hash files since it was made.
    #[doc(hidden)]
    pub fn bytes_hashed(&self) -> u64 {
        self.hashed.load(Ordering::Acquire)
    }

    /// Test seam: treat files up to `limit` bytes as small (rehashed on every
    /// reuse) instead of [`SMALL_FILE_LIMIT`].
    #[doc(hidden)]
    pub fn with_small_file_limit(mut self, limit: u64) -> Self {
        self.small_file_limit = limit;
        self
    }

    /// Measure the checkpoint and require `expected` (ADR 0014 §7). A mismatch
    /// is refused; the caller must not have started anything yet.
    pub fn verify(
        &self,
        model_store: &Path,
        checkpoint: &Path,
        expected: &str,
    ) -> Result<Verification, CheckpointError> {
        self.verify_declared(model_store, checkpoint, expected, None)
    }

    /// [`Self::verify`] for a deployment declaring `declared`
    /// ([`Self::measure_declared`]).
    pub fn verify_declared(
        &self,
        model_store: &Path,
        checkpoint: &Path,
        expected: &str,
        declared: Option<&str>,
    ) -> Result<Verification, CheckpointError> {
        if !keystone_config::effective::is_checkpoint_digest(expected) {
            return Err(CheckpointError::Mismatch);
        }
        let verification = self.measure_declared(model_store, checkpoint, declared)?;
        if verification.manifest.digest != expected {
            return Err(CheckpointError::Mismatch);
        }
        Ok(verification)
    }

    /// [`Self::verify_declared`] with exact-copy safetensors narrowing (#332)
    /// when `allow_narrowing` is true. Also returns the bytes narrowing left
    /// out, so a caller can recognize a count recorded before narrowing.
    pub fn verify_declared_with_narrowing(
        &self,
        model_store: &Path,
        checkpoint: &Path,
        expected: &str,
        declared: Option<&str>,
        allow_narrowing: bool,
    ) -> Result<(Verification, u64), CheckpointError> {
        if !keystone_config::effective::is_checkpoint_digest(expected) {
            return Err(CheckpointError::Mismatch);
        }
        let (verification, diagnostics) = self.measure_declared_with_narrowing(
            model_store,
            checkpoint,
            declared,
            allow_narrowing,
        )?;
        if verification.manifest.digest != expected {
            return Err(CheckpointError::Mismatch);
        }
        Ok((verification, diagnostics.excluded_weight_files.total_bytes))
    }

    /// Owner decision 2026-09-23 (solo first start): size the checkpoint with
    /// the same bounded, confined walk `measure` uses, hashing nothing. Cheap
    /// (a stat per file), so the startup estimate a placement uses is known
    /// before a first start instead of only after the full digest.
    pub fn size(
        &self,
        model_store: &Path,
        checkpoint: &Path,
    ) -> Result<CheckpointSize, CheckpointError> {
        self.size_within(model_store, checkpoint, Confinement::OwnRootOutside)
            .map(|(size, _)| size)
    }

    /// Optional diagnostics for a sizing notice; ordinary `size` never reads
    /// the index, including source previews and launch preparation.
    pub fn size_with_diagnostics(
        &self,
        model_store: &Path,
        checkpoint: &Path,
    ) -> Result<(CheckpointSize, OtherWeightFiles), CheckpointError> {
        let (size, walked) =
            self.size_within(model_store, checkpoint, Confinement::OwnRootOutside)?;
        Ok((size, weight_diagnostics(&walked)))
    }

    /// #332: size the checkpoint, excluding non-indexed `.safetensors` files
    /// proven to be exact tensor-name subsets of `model.safetensors.index.json`
    /// when `allow_narrowing` is true and no `consolidated*.safetensors` file
    /// is present. `total_bytes` and `file_count` always cover the full
    /// checkpoint.
    pub fn size_with_narrowing(
        &self,
        model_store: &Path,
        checkpoint: &Path,
        allow_narrowing: bool,
    ) -> Result<(CheckpointSize, SizingDiagnostics), CheckpointError> {
        let (mut size, walked) =
            self.size_within(model_store, checkpoint, Confinement::OwnRootOutside)?;
        let (excluded_bytes, diagnostics) = narrow_and_diagnose(&walked, allow_narrowing);
        size.weights_bytes = size.weights_bytes.saturating_sub(excluded_bytes).max(0);
        Ok((size, diagnostics))
    }

    fn size_within(
        &self,
        model_store: &Path,
        checkpoint: &Path,
        confinement: Confinement,
    ) -> Result<(CheckpointSize, Vec<Walked>), CheckpointError> {
        let opened = open_checkpoint(model_store, checkpoint, confinement)?;
        let walked = walk(&opened)?;
        let mut size = CheckpointSize {
            weights_bytes: 0,
            file_count: walked.len() as u64,
            total_bytes: 0,
        };
        for file in &walked {
            size.total_bytes = size
                .total_bytes
                .checked_add(file.identity.size)
                .ok_or(CheckpointError::TooLarge)?;
            if is_weight(&file.path) {
                size.weights_bytes = i64::try_from(file.identity.size)
                    .ok()
                    .and_then(|bytes| size.weights_bytes.checked_add(bytes))
                    .ok_or(CheckpointError::TooLarge)?;
            }
        }
        Ok((size, walked))
    }

    /// ADR 0014 §5 amendment A6 (found live 2026-10-02): the weight and total
    /// bytes of the draft model a launch loads beside its checkpoint, sized
    /// with the same confined walk inside its root (an approved root, or the
    /// store a declared drafter resolved into). Zero when there is none. Both
    /// counts travel with the checkpoint's evidence so wire validation keeps
    /// `weights_bytes + excluded_weight_bytes <= total_bytes`.
    pub fn drafter_size(
        &self,
        drafter: Option<&keystone_config::effective::DrafterLocation>,
    ) -> Result<CheckpointSize, CheckpointError> {
        drafter.map_or(
            Ok(CheckpointSize {
                weights_bytes: 0,
                file_count: 0,
                total_bytes: 0,
            }),
            |drafter| {
                // ADR 0014 amendment A6: a draft model stays inside its root; ADR
                // 0008 amendment 2026-10-08: a declared local drafter may lie
                // outside the model store inside its own root, as a local model.
                let confinement = if drafter.outside_root_allowed {
                    Confinement::OwnRootOutside
                } else {
                    Confinement::Store
                };
                self.size_within(&drafter.root, &drafter.path, confinement)
                    .map(|(size, _)| size)
            },
        )
    }

    /// ADR 0014 §5 amendment A6 (found live 2026-10-02): the weight bytes of the
    /// draft model a launch loads beside its checkpoint, sized with the same
    /// confined walk inside its root (an approved root, or the store a
    /// declared drafter resolved into). Zero when there is none. They are
    /// counted into the weights a revision is sized with, so its memory
    /// request and startup peak cover the draft model too.
    pub fn drafter_weights(
        &self,
        drafter: Option<&keystone_config::effective::DrafterLocation>,
    ) -> Result<i64, CheckpointError> {
        self.drafter_size(drafter).map(|size| size.weights_bytes)
    }

    /// Measure the checkpoint: stat every file, reuse cached hashes of files
    /// whose identity is unchanged after rehashing every small file, and hash
    /// everything when anything differs or nothing is cached.
    pub fn measure(
        &self,
        model_store: &Path,
        checkpoint: &Path,
    ) -> Result<Verification, CheckpointError> {
        self.measure_declared(model_store, checkpoint, None)
    }

    /// [`Self::measure`] for a deployment declaring `declared`
    /// (`ModelIdentity::trustable_declaration`: a local source's canonical
    /// `content_fingerprint`, else `None`). In order:
    ///
    /// 1. the cache, exactly as [`Self::measure`] reuses it (a trusted
    ///    declaration's record only while the policy still allows it and the
    ///    deployment still declares it);
    /// 2. ADR 0014 §7 (amendment of 2026-10-08): the hashes Keystone verified
    ///    while it downloaded this checkpoint, while every file keeps the
    ///    stat identity it had then (`fetched`, nothing read);
    /// 3. the declaration, when this host's policy allows it and this host has
    ///    no record of the checkpoint at all (`declared_trusted`, only the
    ///    small files read). A checkpoint this host has seen before (any
    ///    record, now stale) is never trusted again: a changed file is
    ///    measured;
    /// 4. a full hash of every file (`measured`).
    pub fn measure_declared(
        &self,
        model_store: &Path,
        checkpoint: &Path,
        declared: Option<&str>,
    ) -> Result<Verification, CheckpointError> {
        self.measure_all(model_store, checkpoint, declared)
            .map(|(verified, _)| verified)
    }

    /// Read the optional index only while producing control-plane sizing
    /// evidence. Launch, wake and park verification use `measure_declared`.
    pub fn measure_declared_with_diagnostics(
        &self,
        model_store: &Path,
        checkpoint: &Path,
        declared: Option<&str>,
    ) -> Result<(Verification, OtherWeightFiles), CheckpointError> {
        let (verified, walked) = self.measure_all(model_store, checkpoint, declared)?;
        Ok((verified, weight_diagnostics(&walked)))
    }

    /// #332: measure the checkpoint and apply exact-copy safetensors narrowing
    /// to `manifest.weights_bytes` when `allow_narrowing` is true and no
    /// `consolidated*.safetensors` file is present. The canonical `digest`,
    /// `entries`, and `total_bytes` always cover the full checkpoint.
    pub fn measure_declared_with_narrowing(
        &self,
        model_store: &Path,
        checkpoint: &Path,
        declared: Option<&str>,
        allow_narrowing: bool,
    ) -> Result<(Verification, SizingDiagnostics), CheckpointError> {
        let (mut verified, walked) = self.measure_all(model_store, checkpoint, declared)?;
        let (excluded_bytes, diagnostics) = narrow_and_diagnose(&walked, allow_narrowing);
        verified.manifest.weights_bytes = verified
            .manifest
            .weights_bytes
            .saturating_sub(excluded_bytes)
            .max(0);
        Ok((verified, diagnostics))
    }

    fn measure_all(
        &self,
        model_store: &Path,
        checkpoint: &Path,
        declared: Option<&str>,
    ) -> Result<(Verification, Vec<Walked>), CheckpointError> {
        let opened = open_checkpoint(model_store, checkpoint, Confinement::OwnRootOutside)?;
        let key = opened.checkpoint.to_string_lossy().into_owned();
        let lock = {
            let mut locks = self.locks.lock().map_err(|_| CheckpointError::Io)?;
            locks.entry(key.clone()).or_default().clone()
        };
        let _serialized = lock.lock().map_err(|_| CheckpointError::Io)?;
        let walked = walk(&opened)?;
        // SPEC §13: never trust silently. Only the host's policy and a
        // canonical declaration together make one trustable.
        let trusted = declared.filter(|declared| {
            self.trusts_declared() && keystone_config::effective::is_checkpoint_digest(declared)
        });
        let cached = self.cached(&key);
        if let Some(cached) = &cached {
            if let Some(verification) = reuse(
                &opened,
                &walked,
                cached,
                trusted,
                self.small_file_limit,
                &self.hashed,
            )? {
                return Ok((verification, walked));
            }
        }
        if let Some(verification) = self.adopt_fetched(&opened, &key, &walked)? {
            return Ok((verification, walked));
        }
        if let (None, Some(declared)) = (&cached, trusted) {
            let verification = self.trust_declaration(&opened, &key, &walked, declared)?;
            return Ok((verification, walked));
        }
        let files: Vec<&Walked> = walked.iter().collect();
        let hashes = hash_files(&files, &self.hashed)?;
        let record = CacheRecord {
            version: CACHE_VERSION,
            store: opened.store.to_string_lossy().into_owned(),
            checkpoint: key.clone(),
            root: opened.root,
            files: walked
                .iter()
                .zip(&hashes)
                .map(|(file, hash)| CachedFile {
                    path: file.path.clone(),
                    identity: file.identity,
                    sha256: Some(hex::encode(hash)),
                })
                .collect(),
            provenance: DigestProvenance::Measured,
            declared: None,
        };
        let manifest = CheckpointManifest::from_entries(entries(&record))?;
        self.remember(&key, record);
        Ok((
            Verification {
                manifest,
                full_rehash: true,
                provenance: DigestProvenance::Measured,
            },
            walked,
        ))
    }

    /// ADR 0014 §7 (amendment of 2026-10-08): the manifest of a checkpoint
    /// Keystone downloaded, from the hashes each file was verified with as it
    /// was written (`crate::sources::fetched_manifest`). That record is
    /// checked exactly as a cache record is reused: the walked files must be
    /// exactly the downloaded ones (hidden tool files aside, as a walk skips
    /// them), each with the stat identity recorded right after it was
    /// verified, and every small file must still hash to its verified value.
    /// Otherwise `None`, and the checkpoint is measured. No large file is
    /// read, and the manifest is built by the same canonical encoding as a
    /// measurement, so the digest is the one a full read gives.
    fn adopt_fetched(
        &self,
        opened: &Opened,
        key: &str,
        walked: &[Walked],
    ) -> Result<Option<Verification>, CheckpointError> {
        let Some(relative) = opened
            .checkpoint
            .strip_prefix(&opened.store)
            .ok()
            .and_then(Path::to_str)
        else {
            return Ok(None);
        };
        let Some(fetched) = crate::sources::fetched_manifest(&opened.store, relative) else {
            return Ok(None);
        };
        let mut files: Vec<CachedFile> = fetched
            .into_iter()
            .filter(|(path, _)| !hidden(path))
            .map(|(path, verified)| CachedFile {
                path,
                identity: verified.identity,
                sha256: Some(verified.sha256),
            })
            .collect();
        files.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        let record = CacheRecord {
            version: CACHE_VERSION,
            store: opened.store.to_string_lossy().into_owned(),
            checkpoint: key.to_owned(),
            root: opened.root,
            files,
            provenance: DigestProvenance::Fetched,
            declared: None,
        };
        let adopted = reuse(
            opened,
            walked,
            &record,
            None,
            self.small_file_limit,
            &self.hashed,
        )?;
        if adopted.is_some() {
            self.remember(key, record);
        }
        Ok(adopted)
    }

    /// ADR 0014 §7 (amendment of 2026-10-08): take `declared` as this
    /// checkpoint's digest, as the host's policy allows. Only the small files
    /// are hashed, so a later change to one is caught as on every launch; the
    /// stat identity of every file is recorded, so any later change forces a
    /// full measurement.
    fn trust_declaration(
        &self,
        opened: &Opened,
        key: &str,
        walked: &[Walked],
        declared: &str,
    ) -> Result<Verification, CheckpointError> {
        let limit = self.small_file_limit;
        let small: Vec<&Walked> = walked
            .iter()
            .filter(|file| file.identity.size <= limit)
            .collect();
        let mut hashes = hash_files(&small, &self.hashed)?.into_iter();
        let files = walked
            .iter()
            .map(|file| CachedFile {
                path: file.path.clone(),
                identity: file.identity,
                sha256: (file.identity.size <= limit)
                    .then(|| hashes.next().map(hex::encode))
                    .flatten(),
            })
            .collect();
        let record = CacheRecord {
            version: CACHE_VERSION,
            store: opened.store.to_string_lossy().into_owned(),
            checkpoint: key.to_owned(),
            root: opened.root,
            files,
            provenance: DigestProvenance::DeclaredTrusted,
            declared: Some(declared.to_owned()),
        };
        let manifest = CheckpointManifest::declared(declared, entries(&record))?;
        self.remember(key, record);
        Ok(Verification {
            manifest,
            full_rehash: false,
            provenance: DigestProvenance::DeclaredTrusted,
        })
    }

    /// ADR 0028 §7: the digest the cache already proves for this checkpoint,
    /// checked exactly as `measure` reuses it (every stat identity unchanged,
    /// every small file rehashed), and `None` whenever `measure` would have to
    /// hash in full or cannot open it. It never hashes a large file, so a group
    /// Prepare stays cheap; the full measurement is DigestCheckpoint's. A
    /// trusted declaration's digest is known only while the host's policy
    /// still allows trusting it.
    pub fn known_digest(&self, model_store: &Path, checkpoint: &Path) -> Option<String> {
        let opened = open_checkpoint(model_store, checkpoint, Confinement::OwnRootOutside).ok()?;
        let key = opened.checkpoint.to_string_lossy().into_owned();
        let lock = self
            .locks
            .lock()
            .ok()?
            .entry(key.clone())
            .or_default()
            .clone();
        let _serialized = lock.lock().ok()?;
        let cached = self.cached(&key)?;
        let walked = walk(&opened).ok()?;
        let trusted = cached
            .declared
            .as_deref()
            .filter(|_| self.trusts_declared());
        reuse(
            &opened,
            &walked,
            &cached,
            trusted,
            self.small_file_limit,
            &self.hashed,
        )
        .ok()
        .flatten()
        .map(|verification| verification.manifest.digest)
    }

    fn cache_file(&self, key: &str) -> Option<PathBuf> {
        self.cache_dir.as_ref().map(|dir| {
            dir.join(format!(
                "{}.json",
                hex::encode(Sha256::digest(key.as_bytes()))
            ))
        })
    }

    /// SPEC §13.3 / T37: the cache directory for writing, only when it is
    /// private: a missing one is created 0700 (its parent must exist), then it
    /// must pass [`Self::existing_private_cache_dir`].
    fn private_cache_dir(&self) -> Option<&Path> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = self.cache_dir.as_deref()?;
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
        self.existing_private_cache_dir()
    }

    /// SPEC §13.3 / T37: the cache directory for reading, only when it already
    /// exists and is private: a real directory (never a symlink) owned by this
    /// user with no group or other access. Anything else is not used at all.
    /// It creates nothing, so a read (ADR 0028 §7: a group Prepare) leaves the
    /// host as it was.
    fn existing_private_cache_dir(&self) -> Option<&Path> {
        use std::os::unix::fs::MetadataExt;
        let dir = self.cache_dir.as_deref()?;
        let metadata = std::fs::symlink_metadata(dir).ok()?;
        if !metadata.file_type().is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        if metadata.mode() & 0o077 != 0 {
            // Another account may already have written here: nothing in it is
            // trusted.
            return None;
        }
        Some(dir)
    }

    fn cached(&self, key: &str) -> Option<CacheRecord> {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        if let Some(record) = self.memory.lock().ok()?.get(key) {
            return Some(record.clone());
        }
        // Reading creates nothing; `remember` creates the directory on write.
        self.existing_private_cache_dir()?;
        // Never through a symlink, and only a private regular file of ours.
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(self.cache_file(key)?)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.file_type().is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.len() > MAX_CACHE_RECORD_BYTES
        {
            return None;
        }
        let mut bytes = Vec::new();
        file.by_ref()
            .take(MAX_CACHE_RECORD_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        let record: CacheRecord = serde_json::from_slice(&bytes).ok()?;
        (record.version == CACHE_VERSION && record.checkpoint == key).then_some(record)
    }

    /// Best effort: a cache that cannot be written only costs a full hash later.
    /// SPEC §13.3 / T37: written only into a private directory, through a new
    /// 0600 file created exclusively without following links, then renamed.
    fn remember(&self, key: &str, record: CacheRecord) {
        if let (Some(path), Some(dir)) = (self.cache_file(key), self.private_cache_dir()) {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let unique = format!(
                "{}.{}.{}.tmp",
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("record"),
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            let temporary = dir.join(unique);
            let written = serde_json::to_vec(&record)
                .map_err(std::io::Error::other)
                .and_then(|bytes| {
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .open(&temporary)?;
                    file.write_all(&bytes)?;
                    file.sync_all()?;
                    std::fs::rename(&temporary, &path)
                });
            if written.is_err() {
                let _ = std::fs::remove_file(&temporary);
            }
        }
        if let Ok(mut memory) = self.memory.lock() {
            memory.insert(key.to_owned(), record);
        }
    }
}

/// What [`drop_page_cache`] did with one checkpoint's files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageCacheDrop {
    /// Files handed to the advice.
    pub advised: u64,
    /// Files that could not be opened or advised.
    pub failed: u64,
    /// The OS error number of the first failure, when it had one.
    pub first_errno: Option<i32>,
}

/// #226 (SPEC §7.2: on unified memory the page cache and the GPU draw on one
/// pool): hand every regular file of `checkpoint` to `advise`, each opened
/// read-only through the confined walk a measurement uses: inside the model
/// store, or a checkpoint outside it inside its own root, links resolved
/// only inside that root and never followed by the kernel, within the same
/// file, directory and depth bounds. Nothing is read or hashed. A file that
/// cannot be opened or advised is counted and the rest go on; only a
/// checkpoint that cannot be opened or walked is an error.
pub fn drop_page_cache(
    model_store: &Path,
    checkpoint: &Path,
    advise: &dyn Fn(&str, BorrowedFd<'_>) -> std::io::Result<()>,
) -> Result<PageCacheDrop, CheckpointError> {
    let opened = open_checkpoint(model_store, checkpoint, Confinement::OwnRootOutside)?;
    let mut outcome = PageCacheDrop::default();
    for file in walk(&opened)? {
        let advised = open_at(
            file.parent.as_raw_fd(),
            &file.name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
        .and_then(|fd| {
            if fstat(fd.as_raw_fd())?.st_mode & libc::S_IFMT != libc::S_IFREG {
                return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
            }
            advise(&file.path, fd.as_fd())
        });
        match advised {
            Ok(()) => outcome.advised += 1,
            Err(error) => {
                outcome.failed += 1;
                if outcome.failed == 1 {
                    outcome.first_errno = error.raw_os_error();
                }
            }
        }
    }
    Ok(outcome)
}

/// The opened store and checkpoint, with the canonical text containment was
/// checked on.
struct Opened {
    store: PathBuf,
    checkpoint: PathBuf,
    store_fd: Arc<OwnedFd>,
    checkpoint_fd: Arc<OwnedFd>,
    root: (u64, u64),
}

/// One file to measure: how to open it again (its parent's descriptor and its
/// leaf name) and the identity it had when walked.
struct Walked {
    path: String,
    parent: Arc<OwnedFd>,
    name: CString,
    identity: FileIdentity,
}

/// Where a walk is confined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confinement {
    /// Inside the given root only (a draft model inside its approved root).
    Store,
    /// Inside the model store, or a checkpoint outside it inside its own root.
    OwnRootOutside,
}

fn open_checkpoint(
    model_store: &Path,
    checkpoint: &Path,
    confinement: Confinement,
) -> Result<Opened, CheckpointError> {
    if !model_store.is_absolute() || !checkpoint.is_absolute() {
        return Err(CheckpointError::InvalidRoot);
    }
    // The store's own location is the operator's trusted host configuration;
    // canonicalizing it once is the only resolution anything here does.
    let store = model_store
        .canonicalize()
        .map_err(|_| CheckpointError::InvalidRoot)?;
    let canonical = checkpoint
        .canonicalize()
        .map_err(|_| CheckpointError::InvalidRoot)?;
    // Found live 2026-10-03 (the guides name an absolute path as a model):
    // a checkpoint outside the model store is measured inside its own root,
    // its Hugging Face hub directory for a cache snapshot (whose files link to
    // the repository's blobs, and those to the hub's shared blobs) and
    // otherwise its parent directory.
    // Links are confined to that root exactly as to the store, and a root
    // other users may write is refused (ADR 0014 open issue 3: the
    // time-of-check mitigation is a directory others cannot write).
    let (store, outside) = match canonical.strip_prefix(&store) {
        Ok(_) => (store, false),
        Err(_) if confinement == Confinement::OwnRootOutside => (own_root(&canonical)?, true),
        Err(_) => return Err(CheckpointError::InvalidRoot),
    };
    let relative = canonical
        .strip_prefix(&store)
        .map_err(|_| CheckpointError::InvalidRoot)?;
    let parts: Vec<&std::ffi::OsStr> = relative
        .components()
        .map(|c| match c {
            Component::Normal(part) => Ok(part),
            _ => Err(CheckpointError::InvalidRoot),
        })
        .collect::<Result<_, _>>()?;
    if parts.is_empty() || store.to_str().is_none() || canonical.to_str().is_none() {
        return Err(CheckpointError::InvalidRoot);
    }
    let store_fd = Arc::new(open_chain_from_root(&store)?);
    if outside && fstat(store_fd.as_raw_fd()).map_err(os_error)?.st_mode & 0o002 != 0 {
        return Err(CheckpointError::InvalidRoot);
    }
    let mut fd = store_fd.clone();
    for part in parts {
        let name = CString::new(part.as_bytes()).map_err(|_| CheckpointError::InvalidRoot)?;
        fd = Arc::new(
            open_directory(fd.as_raw_fd(), &name).map_err(|_| CheckpointError::InvalidRoot)?,
        );
    }
    let st = fstat(fd.as_raw_fd()).map_err(os_error)?;
    let identity = FileIdentity::of(&st);
    Ok(Opened {
        store,
        checkpoint: canonical,
        store_fd,
        checkpoint_fd: fd,
        root: (identity.device, identity.inode),
    })
}

/// The root a checkpoint outside the model store is confined to: the hub
/// directory of a Hugging Face cache snapshot
/// (`<hub>/models--<org>--<name>/snapshots/<commit>`), else its parent.
fn own_root(canonical: &Path) -> Result<PathBuf, CheckpointError> {
    let parent = canonical.parent().ok_or(CheckpointError::InvalidRoot)?;
    let repository = parent
        .parent()
        .filter(|_| parent.file_name().is_some_and(|name| name == "snapshots"))
        .filter(|repository| {
            repository
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("models--"))
        });
    // The hub's own shared blob store (`<hub>/blobs`) holds the large files
    // a repository's blobs link to, so a snapshot is confined to its hub.
    let root = repository.and_then(Path::parent).unwrap_or(parent);
    if root.parent().is_none() {
        return Err(CheckpointError::InvalidRoot);
    }
    Ok(root.to_path_buf())
}

/// Port of `_open_chain`: open an absolute path one component at a time from
/// `/`, never following a link.
fn open_chain_from_root(path: &Path) -> Result<OwnedFd, CheckpointError> {
    let root = CString::new("/").expect("static");
    let mut fd = open_at(
        libc::AT_FDCWD,
        &root,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    )
    .map_err(|_| CheckpointError::InvalidRoot)?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(part) => {
                let name =
                    CString::new(part.as_bytes()).map_err(|_| CheckpointError::InvalidRoot)?;
                fd = open_directory(fd.as_raw_fd(), &name)
                    .map_err(|_| CheckpointError::InvalidRoot)?;
            }
            _ => return Err(CheckpointError::InvalidRoot),
        }
    }
    Ok(fd)
}

fn open_directory(dir: RawFd, name: &CStr) -> std::io::Result<OwnedFd> {
    open_at(
        dir,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    )
}

fn open_at(dir: RawFd, name: &CStr, flags: i32) -> std::io::Result<OwnedFd> {
    // SAFETY: `name` is a valid NUL-terminated string and the returned
    // descriptor is owned exactly once.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor this function owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat(fd: RawFd) -> std::io::Result<libc::stat> {
    let mut st = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `st` is valid writable storage for one `stat`.
    if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fstat succeeded and initialized it.
    Ok(unsafe { st.assume_init() })
}

fn lstat_at(dir: RawFd, name: &CStr) -> std::io::Result<libc::stat> {
    let mut st = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: valid name and storage; no link is followed.
    if unsafe {
        libc::fstatat(
            dir,
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fstatat succeeded and initialized it.
    Ok(unsafe { st.assume_init() })
}

fn read_link_at(dir: RawFd, name: &CStr) -> Result<Vec<u8>, CheckpointError> {
    let mut buffer = vec![0u8; MAX_PATH_BYTES + 1];
    // SAFETY: the buffer is valid for its length.
    let length =
        unsafe { libc::readlinkat(dir, name.as_ptr(), buffer.as_mut_ptr().cast(), buffer.len()) };
    if length < 0 {
        return Err(os_error(std::io::Error::last_os_error()));
    }
    let length = length as usize;
    if length == 0 || length > MAX_PATH_BYTES {
        return Err(CheckpointError::UnsafeFile);
    }
    buffer.truncate(length);
    Ok(buffer)
}

/// The names in one open directory, without `.` and `..`.
fn list(dir: &OwnedFd) -> Result<Vec<Vec<u8>>, CheckpointError> {
    // SAFETY: duplicating an open descriptor; the duplicate is handed to
    // `fdopendir`, which owns it until `closedir`.
    let duplicate = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 {
        return Err(CheckpointError::Io);
    }
    // SAFETY: `duplicate` is a valid directory descriptor.
    let stream = unsafe { libc::fdopendir(duplicate) };
    if stream.is_null() {
        // SAFETY: fdopendir failed, so the duplicate is still ours to close.
        unsafe { libc::close(duplicate) };
        return Err(CheckpointError::Io);
    }
    // SAFETY: `stream` is a valid directory stream.
    unsafe { libc::rewinddir(stream) };
    let mut names = Vec::new();
    let failed = loop {
        // SAFETY: errno is thread-local; clearing it tells end from error.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `stream` is valid until closedir below.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            // SAFETY: reading this thread's errno.
            break unsafe { *libc::__errno_location() } != 0;
        }
        // SAFETY: `d_name` is NUL-terminated within the entry.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." {
            names.push(name.to_vec());
        }
        if names.len() > MAX_FILES + MAX_DIRECTORIES {
            break true;
        }
    };
    // SAFETY: closes the stream and its duplicated descriptor exactly once.
    unsafe { libc::closedir(stream) };
    if failed {
        return Err(CheckpointError::Io);
    }
    names.sort();
    Ok(names)
}

/// Lexically normalize an absolute path. Sound here only because every
/// component is then opened with `O_NOFOLLOW`: a link anywhere fails closed.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

struct Walker<'a> {
    opened: &'a Opened,
    files: Vec<Walked>,
    directories: usize,
    /// Target directories opened for links, keyed by their store-relative path.
    targets: BTreeMap<PathBuf, Arc<OwnedFd>>,
}

fn walk(opened: &Opened) -> Result<Vec<Walked>, CheckpointError> {
    let mut walker = Walker {
        opened,
        files: Vec::new(),
        directories: 1,
        targets: BTreeMap::new(),
    };
    walker.directory(opened.checkpoint_fd.clone(), &opened.checkpoint, "", 0)?;
    let mut files = walker.files;
    files.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    Ok(files)
}

impl Walker<'_> {
    fn directory(
        &mut self,
        fd: Arc<OwnedFd>,
        canonical: &Path,
        prefix: &str,
        depth: usize,
    ) -> Result<(), CheckpointError> {
        if depth > MAX_DEPTH {
            return Err(CheckpointError::TooLarge);
        }
        for name in list(&fd)? {
            if name.first() == Some(&b'.') {
                continue;
            }
            let text = std::str::from_utf8(&name).map_err(|_| CheckpointError::UnsafeFile)?;
            let path = if prefix.is_empty() {
                text.to_owned()
            } else {
                format!("{prefix}/{text}")
            };
            if !encodable(&path) {
                return Err(CheckpointError::UnsafeFile);
            }
            let leaf = CString::new(name.clone()).map_err(|_| CheckpointError::UnsafeFile)?;
            let st = lstat_at(fd.as_raw_fd(), &leaf).map_err(os_error)?;
            match st.st_mode & libc::S_IFMT {
                libc::S_IFDIR => {
                    self.directories += 1;
                    if self.directories > MAX_DIRECTORIES {
                        return Err(CheckpointError::TooLarge);
                    }
                    let child = open_directory(fd.as_raw_fd(), &leaf).map_err(os_error)?;
                    let opened = FileIdentity::of(&fstat(child.as_raw_fd()).map_err(os_error)?);
                    let seen = FileIdentity::of(&st);
                    if (opened.device, opened.inode) != (seen.device, seen.inode) {
                        return Err(CheckpointError::Changed);
                    }
                    self.directory(Arc::new(child), &canonical.join(text), &path, depth + 1)?;
                }
                libc::S_IFREG => self.push(path, fd.clone(), leaf, FileIdentity::of(&st))?,
                libc::S_IFLNK => {
                    // ADR 0014 §7 (A5): each hop resolves against the directory holding the
                    // link and must stay inside the store; the chain ends at a regular file.
                    let mut holder = canonical.to_path_buf();
                    let mut target = read_link_at(fd.as_raw_fd(), &leaf)?;
                    let mut hops = 1;
                    loop {
                        let resolved = normalize(
                            &holder.join(Path::new(std::ffi::OsStr::from_bytes(&target))),
                        );
                        let (parent, name) = self.link_target(&resolved)?;
                        let st = lstat_at(parent.as_raw_fd(), &name).map_err(os_error)?;
                        match st.st_mode & libc::S_IFMT {
                            libc::S_IFREG => {
                                self.push(path, parent, name, FileIdentity::of(&st))?;
                                break;
                            }
                            libc::S_IFLNK if hops < MAX_LINK_HOPS => {
                                target = read_link_at(parent.as_raw_fd(), &name)?;
                                holder = resolved
                                    .parent()
                                    .ok_or(CheckpointError::UnsafeFile)?
                                    .to_path_buf();
                                hops += 1;
                            }
                            _ => return Err(CheckpointError::UnsafeFile),
                        }
                    }
                }
                _ => return Err(CheckpointError::UnsafeFile),
            }
        }
        Ok(())
    }

    fn push(
        &mut self,
        path: String,
        parent: Arc<OwnedFd>,
        name: CString,
        identity: FileIdentity,
    ) -> Result<(), CheckpointError> {
        if self.files.len() >= MAX_FILES {
            return Err(CheckpointError::TooLarge);
        }
        self.files.push(Walked {
            path,
            parent,
            name,
            identity,
        });
        Ok(())
    }

    /// Open the directory holding a link's target, which must lie inside the
    /// model store, through descriptors from the store's own.
    fn link_target(&mut self, resolved: &Path) -> Result<(Arc<OwnedFd>, CString), CheckpointError> {
        let relative = resolved
            .strip_prefix(&self.opened.store)
            .map_err(|_| CheckpointError::UnsafeFile)?;
        let leaf = relative.file_name().ok_or(CheckpointError::UnsafeFile)?;
        let leaf = CString::new(leaf.as_bytes()).map_err(|_| CheckpointError::UnsafeFile)?;
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        if let Some(fd) = self.targets.get(parent) {
            return Ok((fd.clone(), leaf));
        }
        let mut fd = self.opened.store_fd.clone();
        for component in parent.components() {
            let Component::Normal(part) = component else {
                return Err(CheckpointError::UnsafeFile);
            };
            let name = CString::new(part.as_bytes()).map_err(|_| CheckpointError::UnsafeFile)?;
            fd = Arc::new(open_directory(fd.as_raw_fd(), &name).map_err(os_error)?);
        }
        self.directories += 1;
        if self.directories > MAX_DIRECTORIES {
            return Err(CheckpointError::TooLarge);
        }
        self.targets.insert(parent.to_path_buf(), fd.clone());
        Ok((fd, leaf))
    }
}

/// Reuse the cached hashes when the store, the checkpoint directory, the file
/// set and every file's identity are unchanged and every small file (up to
/// `small_limit` bytes) still hashes to its cached value. A trusted
/// declaration's record is reused only for `trusted`, the declaration the host
/// may trust right now. `None` means a full rehash is required.
fn reuse(
    opened: &Opened,
    walked: &[Walked],
    cached: &CacheRecord,
    trusted: Option<&str>,
    small_limit: u64,
    hashed: &AtomicU64,
) -> Result<Option<Verification>, CheckpointError> {
    if cached.store != opened.store.to_string_lossy()
        || cached.root != opened.root
        || cached.files.len() != walked.len()
        || cached
            .files
            .iter()
            .zip(walked)
            .any(|(cached, file)| cached.path != file.path || cached.identity != file.identity)
    {
        return Ok(None);
    }
    // ADR 0014 §7 (amendment of 2026-10-08): never trust silently. A digest
    // trusted earlier stands only while the host still allows it and the
    // deployment still declares it; otherwise it is measured.
    if cached.provenance == DigestProvenance::DeclaredTrusted
        && (trusted.is_none() || trusted != cached.declared.as_deref())
    {
        return Ok(None);
    }
    let small: Vec<usize> = walked
        .iter()
        .enumerate()
        .filter(|(_, file)| file.identity.size <= small_limit)
        .map(|(index, _)| index)
        .collect();
    let files: Vec<&Walked> = small.iter().map(|index| &walked[*index]).collect();
    let hashes = match hash_files(&files, hashed) {
        Ok(hashes) => hashes,
        // A file that changed under the check is not reusable; hash in full.
        Err(CheckpointError::Changed) => return Ok(None),
        Err(error) => return Err(error),
    };
    if small.iter().zip(&hashes).any(|(index, hash)| {
        cached.files[*index].sha256.as_deref() != Some(hex::encode(hash).as_str())
    }) {
        return Ok(None);
    }
    let manifest = match (cached.provenance, cached.declared.as_deref()) {
        (DigestProvenance::DeclaredTrusted, Some(declared)) => {
            CheckpointManifest::declared(declared, entries(cached))?
        }
        (DigestProvenance::DeclaredTrusted, None) => return Ok(None),
        // A record missing any file's hash cannot name the digest.
        _ if cached.files.iter().any(|file| file.sha256.is_none()) => return Ok(None),
        _ => CheckpointManifest::from_entries(entries(cached))?,
    };
    Ok(Some(Verification {
        manifest,
        full_rehash: false,
        provenance: cached.provenance,
    }))
}

/// The manifest entries a cache record holds.
fn entries(record: &CacheRecord) -> Vec<ManifestEntry> {
    record
        .files
        .iter()
        .map(|file| ManifestEntry {
            path: file.path.clone(),
            size: file.identity.size,
            sha256: file.sha256.clone(),
        })
        .collect()
}

/// Whether a relative path has a component a walk skips (a name starting
/// with `.`: tool metadata, never part of a checkpoint).
fn hidden(path: &str) -> bool {
    path.split('/').any(|part| part.starts_with('.'))
}

/// Hash files in parallel, largest first. Each file is opened from its
/// parent's descriptor without following links, and must keep exactly the
/// identity it was walked with from before the first read to after the last.
/// Every byte read is added to `hashed`.
fn hash_files(files: &[&Walked], hashed: &AtomicU64) -> Result<Vec<[u8; 32]>, CheckpointError> {
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by_key(|index| std::cmp::Reverse(files[*index].identity.size));
    let results: Vec<Mutex<Option<[u8; 32]>>> = files.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let error = Mutex::new(None);
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_WORKERS)
        .min(files.len())
        .max(1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if failed.load(Ordering::Acquire) {
                    return;
                }
                let slot = next.fetch_add(1, Ordering::AcqRel);
                let Some(index) = order.get(slot).copied() else {
                    return;
                };
                match hash_one(files[index], hashed) {
                    Ok(hash) => {
                        if let Ok(mut result) = results[index].lock() {
                            *result = Some(hash);
                        }
                    }
                    Err(cause) => {
                        failed.store(true, Ordering::Release);
                        if let Ok(mut first) = error.lock() {
                            first.get_or_insert(cause);
                        }
                        return;
                    }
                }
            });
        }
    });
    if let Some(cause) = error.into_inner().map_err(|_| CheckpointError::Io)? {
        return Err(cause);
    }
    results
        .into_iter()
        .map(|slot| slot.into_inner().ok().flatten().ok_or(CheckpointError::Io))
        .collect()
}

/// Diagnostic reads are confined like hashing, bounded and best-effort. An
/// unreadable, malformed or unsafe index cannot fail checkpoint measurement.
const MAX_INDEX_BYTES: u64 = 32 << 20;
const MAX_INDEX_TENSORS: usize = 500_000;
const MAX_SAFETENSORS_HEADER_BYTES: u64 = 32 << 20;
/// All the safetensors headers one sizing may read to prove copies, the
/// indexed shards' and the candidates' together. Each header is bounded, but
/// an index may name tens of thousands of shards and their descriptors are
/// held together; past this budget nothing is proven and every file counts.
#[cfg(not(test))]
const MAX_NARROWING_HEADER_BYTES: u64 = 256 << 20;
#[cfg(test)]
const MAX_NARROWING_HEADER_BYTES: u64 = 64 << 10;
const MAX_DIAGNOSTIC_PATH_BYTES: usize = 256;
const MAX_DIAGNOSTIC_FILES: usize = 3;
const MAX_EXCLUDED_DIAGNOSTIC_FILES: usize = 16;

struct RootIndex {
    shards: std::collections::BTreeSet<String>,
    /// Each indexed tensor and the shard `weight_map` assigns it to; `None`
    /// for a tensor the index names more than once with different shards.
    tensors: std::collections::HashMap<String, Option<String>>,
}

/// Keep unique shard values and the tensor-to-shard assignment from
/// `weight_map`, bounded by `MAX_FILES` and `MAX_INDEX_TENSORS`.
struct WeightMap(RootIndex);

impl<'de> Deserialize<'de> for WeightMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        struct NameSeed<'a>(&'a mut std::collections::BTreeSet<String>);
        struct NameVisitor<'a>(&'a mut std::collections::BTreeSet<String>);
        impl<'de> serde::de::Visitor<'de> for NameVisitor<'_> {
            type Value = String;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a relative safetensors shard name")
            }
            fn visit_str<E: serde::de::Error>(self, name: &str) -> Result<String, E> {
                if !encodable(name) || name.contains('\\') || !name.ends_with(".safetensors") {
                    return Err(E::custom("unsafe shard name"));
                }
                if !self.0.contains(name) {
                    if self.0.len() >= MAX_FILES {
                        return Err(E::custom("too many shard names"));
                    }
                    self.0.insert(name.to_owned());
                }
                Ok(name.to_owned())
            }
        }
        impl<'de> serde::de::DeserializeSeed<'de> for NameSeed<'_> {
            type Value = String;
            fn deserialize<D: serde::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<String, D::Error> {
                deserializer.deserialize_str(NameVisitor(self.0))
            }
        }
        impl<'de> serde::de::Visitor<'de> for MapVisitor {
            type Value = WeightMap;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a tensor-to-shard map")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<WeightMap, M::Error> {
                let mut shards = std::collections::BTreeSet::new();
                let mut tensors: std::collections::HashMap<String, Option<String>> =
                    std::collections::HashMap::new();
                while let Some(tensor) = map.next_key::<String>()? {
                    let shard = map.next_value_seed(NameSeed(&mut shards))?;
                    match tensors.get_mut(&tensor) {
                        Some(assigned) => {
                            if assigned.as_deref() != Some(shard.as_str()) {
                                *assigned = None;
                            }
                        }
                        None => {
                            if tensors.len() >= MAX_INDEX_TENSORS {
                                return Err(serde::de::Error::custom("too many indexed tensors"));
                            }
                            tensors.insert(tensor, Some(shard));
                        }
                    }
                }
                Ok(WeightMap(RootIndex { shards, tensors }))
            }
        }
        deserializer.deserialize_map(MapVisitor)
    }
}

fn parse_root_index(files: &[Walked]) -> Option<RootIndex> {
    #[derive(Deserialize)]
    struct Index {
        weight_map: WeightMap,
    }
    let index = files
        .iter()
        .find(|file| file.path == "model.safetensors.index.json")?;
    if index.identity.size > MAX_INDEX_BYTES {
        return None;
    }
    let fd = open_at(
        index.parent.as_raw_fd(),
        &index.name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
    )
    .ok()?;
    if FileIdentity::of(&fstat(fd.as_raw_fd()).ok()?) != index.identity {
        return None;
    }
    let mut reader = std::fs::File::from(fd);
    let mut bytes = Vec::with_capacity(index.identity.size as usize);
    (&mut reader)
        .take(index.identity.size)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 != index.identity.size
        || FileIdentity::of(&fstat(reader.as_raw_fd()).ok()?) != index.identity
    {
        return None;
    }
    let index: Index = serde_json::from_slice(&bytes).ok()?;
    let root = index.weight_map.0;
    if root.shards.is_empty() || root.tensors.is_empty() {
        return None;
    }
    Some(root)
}

fn is_safetensors(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase()
        .ends_with(".safetensors")
}

fn is_consolidated_safetensors(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    name.starts_with("consolidated") && name.ends_with(".safetensors")
}

/// A tensor as a safetensors header describes it, without its byte offsets.
#[derive(PartialEq, Eq, Deserialize)]
struct TensorDescriptor {
    dtype: String,
    shape: Vec<u64>,
}

/// The tensors a safetensors file's JSON header names (excluding
/// `__metadata__`), each with its dtype and shape. `None` on any I/O error,
/// change under the read, oversized or truncated header, malformed JSON, a
/// tensor entry without a dtype and shape, or more than `MAX_INDEX_TENSORS`.
/// The header's length is taken from `budget`; a header the budget cannot
/// cover spends it all (`None`), and every later read then yields `None`.
fn safetensors_header(
    file: &Walked,
    budget: &mut Option<u64>,
) -> Option<std::collections::HashMap<String, TensorDescriptor>> {
    if file.identity.size < 8 || budget.is_none() {
        return None;
    }
    let fd = open_at(
        file.parent.as_raw_fd(),
        &file.name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
    )
    .ok()?;
    let before = fstat(fd.as_raw_fd()).ok()?;
    if before.st_mode & libc::S_IFMT != libc::S_IFREG || FileIdentity::of(&before) != file.identity
    {
        return None;
    }
    let mut reader = std::fs::File::from(fd);
    let mut len_buf = [0u8; 8];
    reader.read_exact(&mut len_buf).ok()?;
    let header_len = u64::from_le_bytes(len_buf);
    if header_len == 0
        || header_len > MAX_SAFETENSORS_HEADER_BYTES
        || 8u64
            .checked_add(header_len)
            .is_none_or(|end| end > file.identity.size)
    {
        return None;
    }
    *budget = budget.and_then(|left| left.checked_sub(header_len));
    if budget.is_none() {
        return None;
    }
    let mut header = vec![0u8; usize::try_from(header_len).ok()?];
    reader.read_exact(&mut header).ok()?;
    if FileIdentity::of(&fstat(reader.as_raw_fd()).ok()?) != file.identity {
        return None;
    }

    struct Tensors(std::collections::HashMap<String, TensorDescriptor>);
    impl<'de> Deserialize<'de> for Tensors {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Tensors;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a safetensors JSON header object")
                }
                fn visit_map<M: serde::de::MapAccess<'de>>(
                    self,
                    mut map: M,
                ) -> Result<Self::Value, M::Error> {
                    let mut tensors = std::collections::HashMap::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if key == "__metadata__" {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                            continue;
                        }
                        if tensors.len() >= MAX_INDEX_TENSORS {
                            return Err(serde::de::Error::custom("too many tensors"));
                        }
                        let descriptor = map.next_value::<TensorDescriptor>()?;
                        if tensors.insert(key, descriptor).is_some() {
                            return Err(serde::de::Error::custom("repeated tensor"));
                        }
                    }
                    Ok(Tensors(tensors))
                }
            }
            deserializer.deserialize_map(Visitor)
        }
    }
    serde_json::from_slice::<Tensors>(&header)
        .ok()
        .map(|tensors| tensors.0)
}

/// The dtype and shape of every tensor the root index names, read from the
/// header of the shard `weight_map` assigns it to and from no other. A tensor
/// whose assigned shard is missing, cannot be read or does not hold it, or
/// that the index assigns to two shards, is left out, so nothing can be
/// proven a copy of it. When the shards' headers exceed `budget`, no tensor
/// is described at all.
fn indexed_descriptors(
    files: &[Walked],
    index: &RootIndex,
    budget: &mut Option<u64>,
) -> std::collections::HashMap<String, TensorDescriptor> {
    let mut descriptors = std::collections::HashMap::new();
    for shard in files.iter().filter(|f| index.shards.contains(&f.path)) {
        for (name, descriptor) in safetensors_header(shard, budget).unwrap_or_default() {
            if index.tensors.get(&name).and_then(Option::as_deref) == Some(shard.path.as_str()) {
                descriptors.insert(name, descriptor);
            }
        }
    }
    if budget.is_none() {
        descriptors.clear();
    }
    descriptors
}

/// #332 (owner decision 2026-12-07): a `.safetensors` file the index does not
/// name is a proven copy of the indexed set when its header holds at least
/// one tensor and every tensor in it is named by the index with the same
/// dtype and shape in the indexed shard's header. Payload bytes are not read.
/// Anything else, including any header that cannot be read, is not proven.
fn is_proven_safetensors_copy(
    file: &Walked,
    indexed: &std::collections::HashMap<String, TensorDescriptor>,
    budget: &mut Option<u64>,
) -> bool {
    safetensors_header(file, budget).is_some_and(|tensors| {
        !tensors.is_empty()
            && tensors
                .iter()
                .all(|(name, descriptor)| indexed.get(name) == Some(descriptor))
    })
}

fn push_diagnostic_file(
    files: &mut Vec<OtherWeightFile>,
    max_files: usize,
    path: &str,
    bytes: u64,
) {
    if path.len() > MAX_DIAGNOSTIC_PATH_BYTES
        || !path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-/+=@".contains(&byte))
        || (files.len() == max_files && files.last().is_some_and(|last| last.bytes >= bytes))
    {
        return;
    }
    let position = files.partition_point(|entry| entry.bytes >= bytes);
    if files.len() == max_files {
        files.pop();
    }
    files.insert(
        position,
        OtherWeightFile {
            path: path.to_owned(),
            bytes,
        },
    );
}

fn narrow_and_diagnose(files: &[Walked], allow_narrowing: bool) -> (i64, SizingDiagnostics) {
    let Some(index) = parse_root_index(files) else {
        return (0, SizingDiagnostics::default());
    };
    let can_narrow = allow_narrowing
        && !files
            .iter()
            .any(|file| is_consolidated_safetensors(&file.path));
    let mut excluded_bytes: i64 = 0;
    let mut diag = SizingDiagnostics::default();
    // Read the indexed shards' headers only when a file could be a copy.
    let mut indexed = None;
    let mut budget = Some(MAX_NARROWING_HEADER_BYTES);
    for file in files {
        if !is_weight(&file.path) || index.shards.contains(&file.path) {
            continue;
        }
        let proven = can_narrow && is_safetensors(&file.path) && {
            let indexed =
                indexed.get_or_insert_with(|| indexed_descriptors(files, &index, &mut budget));
            is_proven_safetensors_copy(file, indexed, &mut budget)
        };
        if proven {
            if let Some(next) = i64::try_from(file.identity.size)
                .ok()
                .and_then(|bytes| excluded_bytes.checked_add(bytes))
            {
                excluded_bytes = next;
                diag.excluded_weight_files.file_count =
                    diag.excluded_weight_files.file_count.saturating_add(1);
                diag.excluded_weight_files.total_bytes = diag
                    .excluded_weight_files
                    .total_bytes
                    .saturating_add(file.identity.size);
                push_diagnostic_file(
                    &mut diag.excluded_weight_files.files,
                    MAX_EXCLUDED_DIAGNOSTIC_FILES,
                    &file.path,
                    file.identity.size,
                );
                continue;
            }
        }
        diag.other_weight_files.file_count = diag.other_weight_files.file_count.saturating_add(1);
        diag.other_weight_files.total_bytes = diag
            .other_weight_files
            .total_bytes
            .saturating_add(file.identity.size);
        push_diagnostic_file(
            &mut diag.other_weight_files.files,
            MAX_DIAGNOSTIC_FILES,
            &file.path,
            file.identity.size,
        );
    }
    (excluded_bytes, diag)
}

fn weight_diagnostics(files: &[Walked]) -> OtherWeightFiles {
    narrow_and_diagnose(files, false).1.other_weight_files
}

fn hash_one(file: &Walked, hashed: &AtomicU64) -> Result<[u8; 32], CheckpointError> {
    let fd = open_at(
        file.parent.as_raw_fd(),
        &file.name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
    )
    .map_err(os_error)?;
    let before = fstat(fd.as_raw_fd()).map_err(os_error)?;
    if before.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(CheckpointError::UnsafeFile);
    }
    if FileIdentity::of(&before) != file.identity {
        return Err(CheckpointError::Changed);
    }
    let mut reader = std::fs::File::from(fd);
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    let mut remaining = file.identity.size;
    while remaining > 0 {
        let want = usize::try_from(remaining.min(CHUNK as u64)).map_err(|_| CheckpointError::Io)?;
        let read = reader.read(&mut buffer[..want]).map_err(os_error)?;
        if read == 0 {
            return Err(CheckpointError::Changed);
        }
        digest.update(&buffer[..read]);
        hashed.fetch_add(read as u64, Ordering::Relaxed);
        remaining -= read as u64;
    }
    let after = fstat(reader.as_raw_fd()).map_err(os_error)?;
    if FileIdentity::of(&after) != file.identity {
        return Err(CheckpointError::Changed);
    }
    Ok(digest.finalize().into())
}

#[cfg(test)]
mod tests;
