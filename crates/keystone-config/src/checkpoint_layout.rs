//! ADR 0028 §5 (amendment of 2026-10-07): how a checkpoint's weights split
//! across the ranks of a group, read from its safetensors headers.
//!
//! A safetensors file starts with an 8-byte little-endian header length and a
//! JSON header naming every tensor with its dtype, shape and byte range, so
//! the layout is read without touching the tensor data. What the engines
//! split is classed by name and shape (vLLM 0.30, SGLang 0.5.21 and
//! TensorFold 0.6.5 read alike; ADR 0028 §5 cites the sources):
//!
//! - inside a numbered decoder layer (`layers.N.`, `h.N.`, `blocks.N.`),
//!   projections and experts of two or more dimensions are sharded across
//!   the tensor-parallel ranks of the stage that holds the layer;
//! - kept whole on every rank: tensors of at most one dimension (norms,
//!   biases, quantization scales, `A_log`, `dt_bias`), MoE routers
//!   (`mlp.gate.weight`, `shared_expert_gate`) and the low-rank and indexer
//!   projections of latent attention (`q_a_proj`, `kv_a_proj_with_mqa`,
//!   `indexer`, `f_a_proj`, `g_a_proj`);
//! - everything outside the layers (embeddings, output head, final norm,
//!   n-gram tables, multimodal towers and projectors) counts as whole, as
//!   does any weight file that is not safetensors.
//!
//! Counting the vocabulary tensors whole is conservative for vLLM and SGLang,
//! which shard them, and exact for TensorFold, which keeps the embeddings whole.
//! When a model has fewer key-value heads than tensor-parallel ranks, vLLM and
//! SGLang replicate its key and value projections; that case is not modeled.
//!
//! ADR 0014 amendment A20 (owner decision 2026-10-09): the same pass finds the
//! tables an engine option can keep on disk (`disk_tables::is_table_tensor`),
//! with their bytes, how many there are, what of them the layout splits, and
//! the largest layer without them.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, OsStr};
use std::io::Read;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub use keystone_domain::disk_tables::CheckpointTables;
pub use keystone_domain::member_weights::CheckpointLayout;
use serde_json::Value;

/// The largest header read: the safetensors format caps it at 100 MB.
const MAX_HEADER_BYTES: u64 = 100_000_000;

/// The checkpoint's layout from the safetensors files at `root` and one
/// directory level below (as the launch sizes its weights); `None` when it
/// has none or one cannot be read.
pub fn read_checkpoint_layout(root: &Path) -> Option<CheckpointLayout> {
    read_header_facts(root).0
}

/// ADR 0014 amendment A20: the checkpoint's tables, from the same headers as
/// its layout; `None` when it has none or a header cannot be read.
pub fn read_checkpoint_tables(root: &Path) -> Option<CheckpointTables> {
    read_header_facts(root).1
}

/// The layout and the tables from one read of the headers.
pub fn read_header_facts(root: &Path) -> (Option<CheckpointLayout>, Option<CheckpointTables>) {
    scan(root).unwrap_or((None, None))
}

fn scan(root: &Path) -> Option<(Option<CheckpointLayout>, Option<CheckpointTables>)> {
    let mut files = Vec::new();
    collect(root, 1, &mut files)?;
    if files.is_empty() {
        return None;
    }
    files.sort();
    let mut layers: BTreeMap<String, i64> = BTreeMap::new();
    let mut resident_layers: BTreeMap<String, i64> = BTreeMap::new();
    let mut tables: BTreeSet<String> = BTreeSet::new();
    let (mut sharded, mut table_bytes, mut table_sharded) = (0i64, 0i64, 0i64);
    for file in files {
        for (name, bytes, dims) in tensors(&read_header(&file)?)? {
            let table = keystone_domain::disk_tables::table_of(name);
            if let Some(table) = table {
                table_bytes = table_bytes.checked_add(bytes)?;
                if !tables.contains(table) {
                    tables.insert(table.to_owned());
                }
            }
            let Some(layer) = sharded_layer(name, dims) else {
                continue;
            };
            sharded = sharded.checked_add(bytes)?;
            let total = layers.entry(layer.clone()).or_default();
            *total = total.checked_add(bytes)?;
            let resident = resident_layers.entry(layer).or_default();
            if table.is_some() {
                table_sharded = table_sharded.checked_add(bytes)?;
            } else {
                *resident = resident.checked_add(bytes)?;
            }
        }
    }
    let layout = CheckpointLayout {
        sharded_bytes: sharded,
        layer_count: u32::try_from(layers.len()).ok()?,
        largest_layer_bytes: layers.values().copied().max().unwrap_or(0),
    };
    let tables = CheckpointTables {
        bytes: table_bytes,
        count: u32::try_from(tables.len()).ok()?,
        sharded_bytes: table_sharded,
        resident_largest_layer_bytes: resident_layers.values().copied().max().unwrap_or(0),
    };
    Some((
        layout.is_valid().then_some(layout),
        tables.is_valid().then_some(tables),
    ))
}

fn collect(dir: &Path, depth: u8, files: &mut Vec<std::path::PathBuf>) -> Option<()> {
    for entry in std::fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        let metadata = std::fs::metadata(&path).ok()?;
        if metadata.is_dir() {
            if depth > 0 {
                collect(&path, depth - 1, files)?;
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("safetensors") {
            files.push(path);
        }
    }
    Some(())
}

fn read_header(path: &Path) -> Option<Value> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut length = [0u8; 8];
    file.read_exact(&mut length).ok()?;
    let length = u64::from_le_bytes(length);
    if length > MAX_HEADER_BYTES {
        return None;
    }
    let mut header = Vec::with_capacity(usize::try_from(length).ok()?);
    file.take(length).read_to_end(&mut header).ok()?;
    if header.len() as u64 != length {
        return None;
    }
    serde_json::from_slice(&header).ok()
}

/// Every tensor of one header with its name, bytes and dimensions; `None` for
/// a header that is not a safetensors one.
fn tensors(header: &Value) -> Option<Vec<(&str, i64, usize)>> {
    let mut out = Vec::new();
    for (name, tensor) in header.as_object()? {
        if name == "__metadata__" {
            continue;
        }
        let offsets = tensor.get("data_offsets")?.as_array()?;
        let (Some(start), Some(end)) = (offsets.first()?.as_i64(), offsets.get(1)?.as_i64()) else {
            return None;
        };
        let bytes = end.checked_sub(start).filter(|bytes| *bytes >= 0)?;
        let dims = tensor.get("shape")?.as_array()?.len();
        out.push((name.as_str(), bytes, dims));
    }
    Some(out)
}

/// The decoder layer a tensor named `name` of `dims` dimensions is a shard
/// of, or `None` when every rank keeps it whole.
pub fn sharded_layer(name: &str, dims: usize) -> Option<String> {
    const MULTIMODAL: &[&str] = &["vision", "visual", "audio", "image", "mm_projector"];
    const WHOLE: &[&str] = &[
        ".gate.weight",
        "shared_expert_gate",
        "q_a_proj",
        "kv_a_proj_with_mqa",
        ".indexer.",
        "f_a_proj",
        "g_a_proj",
    ];
    if dims < 2
        || MULTIMODAL.iter().any(|part| name.contains(part))
        || WHOLE.iter().any(|part| name.contains(part))
    {
        return None;
    }
    let parts: Vec<&str> = name.split('.').collect();
    parts.windows(2).enumerate().find_map(|(at, pair)| {
        (matches!(pair[0], "layers" | "h" | "blocks")
            && !pair[1].is_empty()
            && pair[1].bytes().all(|b| b.is_ascii_digit()))
        .then(|| parts[..at + 2].join("."))
    })
}

/// ADR 0029 §9: the GGUF model a llama.cpp launch renders as `--model`,
/// picked from the checkpoint directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GgufPick {
    /// Relative to the checkpoint: the single file, or the first shard of a
    /// split model (`<name>-00001-of-0000N.gguf`), which llama-server loads
    /// the others from.
    pub file: PathBuf,
    /// Every file the model loads, relative to the checkpoint.
    pub files: Vec<PathBuf>,
}

/// One GGUF model in a checkpoint: a single file or a split set.
#[derive(Debug)]
struct GgufCandidate {
    first: PathBuf,
    files: Vec<PathBuf>,
    complete: bool,
    has_first: bool,
}

/// The most candidates a refusal names.
const NAMED_CANDIDATES: usize = 8;

/// ADR 0029 §9: the GGUF to render from the checkpoint at `root`. With
/// `gguf_file` (`engine_config.llamacpp.gguf_file`) it is that file, a
/// single model or the first shard of a split one; without, the checkpoint
/// must hold exactly one model: one `.gguf` that is not a multimodal
/// projector (`mmproj` in its name), or one complete split set. Files are
/// looked for in the checkpoint and one directory level below it, as the
/// checkpoint's layout is read. Refusals name the candidates, relative to
/// the checkpoint.
pub fn pick_gguf(root: &Path, gguf_file: Option<&str>) -> Result<GgufPick, String> {
    pick_gguf_with_ple(root, gguf_file, None)
}

/// [`pick_gguf`], excluding a declared external `ple_file` (`--ple`) from the
/// model candidates and permitting a split model to omit replaced non-first
/// shard(s) when `ple_file` is supplied (matching llama.cpp PR #31185).
pub fn pick_gguf_with_ple(
    root: &Path,
    gguf_file: Option<&str>,
    ple_file: Option<&str>,
) -> Result<GgufPick, String> {
    let excluded = ple_file
        .map(crate::llamacpp::checkpoint_ple_file)
        .transpose()?;
    let candidates = gguf_candidates_excluding(root, excluded.as_deref())?;
    choose_gguf_candidate(
        &candidates,
        gguf_file,
        "checkpoint",
        "engine_config.llamacpp.gguf_file",
        excluded.is_some(),
    )
}

/// The draft GGUF to render as `--model-draft` from `model.draft` at `root`,
/// confined strictly to `root`.
pub fn pick_draft_gguf(root: &Path, draft_gguf_file: Option<&str>) -> Result<GgufPick, String> {
    pick_draft_gguf_confined(root, root, false, draft_gguf_file)
}

/// The draft GGUF to render as `--model-draft` from `model.draft` at
/// `draft_dir`, walking only confined entries via directory descriptors using
/// the same store / outside-store Hugging Face hub boundary and hop-by-hop
/// symlink rules as `CheckpointVerifier`.
pub fn pick_draft_gguf_confined(
    confinement_root: &Path,
    draft_dir: &Path,
    outside_root_allowed: bool,
    draft_gguf_file: Option<&str>,
) -> Result<GgufPick, String> {
    pick_draft_gguf_confined_measured(
        confinement_root,
        draft_dir,
        outside_root_allowed,
        draft_gguf_file,
    )
    .map(|(pick, _)| pick)
}

/// [`pick_draft_gguf_confined`], also returning the total byte size of the
/// selected shard(s) as measured directly through the confined directory
/// descriptors during the walk (never reopening paths by name).
pub fn pick_draft_gguf_confined_measured(
    confinement_root: &Path,
    draft_dir: &Path,
    outside_root_allowed: bool,
    draft_gguf_file: Option<&str>,
) -> Result<(GgufPick, i64), String> {
    let (candidates, sizes) =
        confined_draft_gguf_candidates(confinement_root, draft_dir, outside_root_allowed)?;
    let pick = choose_gguf_candidate(
        &candidates,
        draft_gguf_file,
        "draft model",
        "engine_config.llamacpp.draft_gguf_file",
        false,
    )?;
    let mut total = 0i64;
    for file in &pick.files {
        let bytes = *sizes
            .get(file)
            .ok_or_else(|| "the draft model file cannot be measured".to_owned())?;
        total = total
            .checked_add(bytes)
            .ok_or_else(|| "the draft model size overflows".to_owned())?;
    }
    Ok((pick, total))
}

fn choose_gguf_candidate(
    candidates: &[GgufCandidate],
    gguf_file: Option<&str>,
    label: &str,
    field: &str,
    allow_incomplete_split: bool,
) -> Result<GgufPick, String> {
    let chosen = match gguf_file {
        Some(value) => {
            let wanted = crate::llamacpp::checkpoint_file(value)?;
            if is_projector(&wanted) {
                return Err(format!(
                    "`{value}` is a multimodal projector; name it in \
                     engine_config.llamacpp.mmproj_file"
                ));
            }
            if let Some(found) = candidates.iter().find(|c| c.first == wanted) {
                found
            } else if let Some(split) = candidates.iter().find(|c| c.files.contains(&wanted)) {
                return Err(format!(
                    "`{value}` is one shard of a split model; name its first shard `{}`",
                    split.first.display()
                ));
            } else {
                return Err(format!("`{value}` is not a GGUF model file in the {label}"));
            }
        }
        None => match candidates {
            [] => {
                return Err(format!(
                    "the {label} holds no GGUF model file (a `.gguf` that is not a \
                     multimodal projector)"
                ))
            }
            [one] => one,
            several => {
                let mut names: Vec<String> = several
                    .iter()
                    .take(NAMED_CANDIDATES)
                    .map(|c| format!("`{}`", c.first.display()))
                    .collect();
                if several.len() > NAMED_CANDIDATES {
                    names.push(format!("and {} more", several.len() - NAMED_CANDIDATES));
                }
                return Err(format!(
                    "the {label} holds several GGUF models ({}); name one in {field}",
                    names.join(", ")
                ));
            }
        },
    };
    if !chosen.complete && !(allow_incomplete_split && chosen.has_first) {
        return Err(format!(
            "the split model `{}` is missing shards in the {label}",
            chosen.first.display()
        ));
    }
    Ok(GgufPick {
        file: chosen.first.clone(),
        files: chosen.files.clone(),
    })
}

/// ADR 0029 §9: the multimodal projector `engine_config.llamacpp.mmproj_file`
/// names, a regular file inside the checkpoint at `root`, relative to it.
pub fn projector_file(root: &Path, mmproj_file: &str) -> Result<PathBuf, String> {
    let relative = crate::llamacpp::checkpoint_file(mmproj_file)?;
    if std::fs::metadata(root.join(&relative)).is_ok_and(|metadata| metadata.is_file()) {
        Ok(relative)
    } else {
        Err(format!("`{mmproj_file}` is not a file in the checkpoint"))
    }
}

/// The external PLE / Engram table shard `engine_config.llamacpp.ple_file`
/// names, a regular file inside the checkpoint at `root`, relative to it.
pub fn ple_file(root: &Path, ple_file: &str) -> Result<PathBuf, String> {
    let relative = crate::llamacpp::checkpoint_ple_file(ple_file)?;
    if std::fs::metadata(root.join(&relative)).is_ok_and(|metadata| metadata.is_file()) {
        Ok(relative)
    } else {
        Err(format!("`{ple_file}` is not a file in the checkpoint"))
    }
}

/// Read the lazy PLE/Engram disk-table facts from the GGUF tensor headers of
/// a llama.cpp checkpoint's selected shards (and optional `ple_file`).
pub fn read_gguf_tables(
    checkpoint: &Path,
    gguf_file: Option<&str>,
    ple: Option<&str>,
) -> Option<CheckpointTables> {
    let pick = pick_gguf_with_ple(checkpoint, gguf_file, ple).ok()?;
    let mut paths: Vec<PathBuf> = pick.files.iter().map(|f| checkpoint.join(f)).collect();
    if let Some(ple_name) = ple {
        let rel = ple_file(checkpoint, ple_name).ok()?;
        paths.push(checkpoint.join(rel));
    }
    let mut bytes = 0i64;
    let mut count = 0u32;
    for path in &paths {
        let summary = crate::gguf::read_tensor_summary_file(path).ok()?;
        bytes = bytes.checked_add(summary.lazy_table_bytes)?;
        count = count.checked_add(summary.lazy_table_count)?;
    }
    let tables = CheckpointTables {
        bytes,
        count,
        sharded_bytes: 0,
        resident_largest_layer_bytes: 0,
    };
    tables.is_valid().then_some(tables)
}

fn is_projector(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains("mmproj"))
}

/// `<prefix>-<index>-of-<total>.gguf`, llama.cpp's split naming
/// (`llama_split_path`: five digits each, the index from 1, lowercase `.gguf`).
pub(crate) fn shard_of(name: &str) -> Option<(&str, u32, u32)> {
    let stem = name.strip_suffix(".gguf")?;
    let (rest, total) = stem.rsplit_once("-of-")?;
    let (prefix, index) = rest.rsplit_once('-')?;
    let number = |digits: &str| {
        (digits.len() == 5 && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse::<u32>().ok())
            .flatten()
    };
    let (index, total) = (number(index)?, number(total)?);
    (index >= 1 && index <= total).then_some((prefix, index, total))
}

const MAX_DRAFT_DEPTH: usize = 16;
const MAX_DRAFT_DIRECTORIES: usize = 1_024;
const MAX_DRAFT_FILES: usize = 65_536;
const MAX_DRAFT_LINK_HOPS: usize = 8;
const MAX_DRAFT_PATH_BYTES: usize = 4_096;

fn gguf_candidates_excluding(
    root: &Path,
    excluded: Option<&Path>,
) -> Result<Vec<GgufCandidate>, String> {
    let mut files = Vec::new();
    collect_gguf(root, Path::new(""), 1, &mut files)
        .ok_or("the checkpoint directory cannot be read")?;
    if let Some(skip) = excluded {
        files.retain(|path| path != skip);
    }
    Ok(candidates_from_files(files))
}

struct OpenedDraft {
    boundary: PathBuf,
    draft: PathBuf,
    boundary_fd: Arc<OwnedFd>,
    draft_fd: Arc<OwnedFd>,
}

fn open_draft_confined(
    confinement_root: &Path,
    draft_dir: &Path,
    outside_root_allowed: bool,
) -> Result<OpenedDraft, String> {
    if !confinement_root.is_absolute() || !draft_dir.is_absolute() {
        return Err("the draft model directory cannot be read".into());
    }
    let canonical = std::fs::canonicalize(draft_dir)
        .map_err(|_| "the draft model directory cannot be read".to_owned())?;
    let (boundary, outside) = match std::fs::canonicalize(confinement_root) {
        Ok(store) if canonical.starts_with(&store) => (store, false),
        _ if outside_root_allowed => (draft_own_root(&canonical)?, true),
        Ok(_) => return Err("the draft model lies outside its approved store".into()),
        Err(_) => return Err("the draft model directory cannot be read".into()),
    };
    let relative = canonical
        .strip_prefix(&boundary)
        .map_err(|_| "the draft model directory cannot be read".to_owned())?;
    let parts: Vec<&OsStr> = relative
        .components()
        .map(|c| match c {
            Component::Normal(part) => Ok(part),
            _ => Err("the draft model directory cannot be read".to_owned()),
        })
        .collect::<Result<_, _>>()?;
    if (outside && parts.is_empty()) || boundary.to_str().is_none() || canonical.to_str().is_none()
    {
        return Err("the draft model directory cannot be read".into());
    }
    let boundary_fd = Arc::new(open_chain_from_root(&boundary)?);
    if outside
        && fstat_fd(boundary_fd.as_raw_fd())
            .map_err(|_| "the draft model directory cannot be read".to_owned())?
            .st_mode
            & 0o002
            != 0
    {
        return Err("the draft model root is writable by other users".into());
    }
    let mut fd = boundary_fd.clone();
    for part in parts {
        let name = CString::new(part.as_bytes())
            .map_err(|_| "the draft model directory cannot be read".to_owned())?;
        fd = Arc::new(
            open_directory_fd(fd.as_raw_fd(), &name)
                .map_err(|_| "the draft model directory cannot be read".to_owned())?,
        );
    }
    Ok(OpenedDraft {
        boundary,
        draft: canonical,
        boundary_fd,
        draft_fd: fd,
    })
}

/// Mirror `CheckpointVerifier::own_root`: a Hugging Face cache snapshot
/// (`<hub>/models--<org>--<name>/snapshots/<commit>`) is confined to `<hub>`
/// (so both repository blobs and shared hub blobs stay inside the boundary);
/// any other local directory outside the store is confined to its parent.
fn draft_own_root(canonical: &Path) -> Result<PathBuf, String> {
    let parent = canonical
        .parent()
        .ok_or_else(|| "the draft model directory cannot be read".to_owned())?;
    let repository = parent
        .parent()
        .filter(|_| parent.file_name().is_some_and(|name| name == "snapshots"))
        .filter(|repository| {
            repository
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("models--"))
        });
    let root = repository.and_then(Path::parent).unwrap_or(parent);
    if root.parent().is_none() {
        return Err("the draft model directory cannot be read".into());
    }
    Ok(root.to_path_buf())
}

fn open_chain_from_root(path: &Path) -> Result<OwnedFd, String> {
    let root = CString::new("/").expect("static");
    let mut fd = open_at_fd(
        libc::AT_FDCWD,
        &root,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    )
    .map_err(|_| "the draft model directory cannot be read".to_owned())?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(part) => {
                let name = CString::new(part.as_bytes())
                    .map_err(|_| "the draft model directory cannot be read".to_owned())?;
                fd = open_directory_fd(fd.as_raw_fd(), &name)
                    .map_err(|_| "the draft model directory cannot be read".to_owned())?;
            }
            _ => return Err("the draft model directory cannot be read".into()),
        }
    }
    Ok(fd)
}

fn open_directory_fd(dir: RawFd, name: &CStr) -> std::io::Result<OwnedFd> {
    open_at_fd(
        dir,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    )
}

fn open_at_fd(dir: RawFd, name: &CStr, flags: i32) -> std::io::Result<OwnedFd> {
    // SAFETY: `name` is a valid NUL-terminated string and the returned fd is
    // owned exactly once.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor owned by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat_fd(fd: RawFd) -> std::io::Result<libc::stat> {
    let mut st = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `st` is valid writable storage for one `stat`.
    if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

fn lstat_at_fd(dir: RawFd, name: &CStr) -> std::io::Result<libc::stat> {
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
    // SAFETY: `fstatat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

fn read_link_at_fd(dir: RawFd, name: &CStr) -> Result<Vec<u8>, String> {
    let mut buffer = vec![0u8; MAX_DRAFT_PATH_BYTES + 1];
    // SAFETY: `buffer` is valid for its length.
    let length =
        unsafe { libc::readlinkat(dir, name.as_ptr(), buffer.as_mut_ptr().cast(), buffer.len()) };
    if length < 0 {
        return Err("the draft model contains an unsafe symbolic link".into());
    }
    let length = length as usize;
    if length == 0 || length > MAX_DRAFT_PATH_BYTES {
        return Err("the draft model contains an unsafe symbolic link".into());
    }
    buffer.truncate(length);
    Ok(buffer)
}

fn list_dir_fd(dir: &OwnedFd) -> Result<Vec<Vec<u8>>, String> {
    // SAFETY: duplicating an open directory fd for `fdopendir`.
    let duplicate = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 {
        return Err("the draft model directory cannot be read".into());
    }
    // SAFETY: `duplicate` is a valid directory descriptor.
    let stream = unsafe { libc::fdopendir(duplicate) };
    if stream.is_null() {
        // SAFETY: `fdopendir` failed so we still own `duplicate`.
        unsafe { libc::close(duplicate) };
        return Err("the draft model directory cannot be read".into());
    }
    // SAFETY: `stream` is a valid directory stream.
    unsafe { libc::rewinddir(stream) };
    let mut names = Vec::new();
    let failed = loop {
        // SAFETY: thread-local errno cleared before `readdir`.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `stream` is valid until `closedir`.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            // SAFETY: reading thread-local errno.
            break unsafe { *libc::__errno_location() } != 0;
        }
        // SAFETY: `d_name` is NUL-terminated within the entry.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." {
            names.push(name.to_vec());
        }
        if names.len() > MAX_DRAFT_FILES + MAX_DRAFT_DIRECTORIES {
            break true;
        }
    };
    // SAFETY: closes `stream` and its duplicated descriptor once.
    unsafe { libc::closedir(stream) };
    if failed {
        return Err("the draft model directory cannot be read".into());
    }
    names.sort();
    Ok(names)
}

fn normalize_abs(path: &Path) -> PathBuf {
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

struct DraftWalker<'a> {
    opened: &'a OpenedDraft,
    files: Vec<PathBuf>,
    sizes: BTreeMap<PathBuf, i64>,
    entries: usize,
    directories: usize,
    targets: BTreeMap<PathBuf, Arc<OwnedFd>>,
}

impl DraftWalker<'_> {
    fn directory(
        &mut self,
        fd: Arc<OwnedFd>,
        canonical: &Path,
        relative: &Path,
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_DRAFT_DEPTH {
            return Err("the draft model directory exceeds the maximum depth".into());
        }
        for name in list_dir_fd(&fd)? {
            // Match checkpoint.rs: dot-prefixed entries are tool metadata,
            // never part of a checkpoint or draft model.
            if name.first() == Some(&b'.') {
                continue;
            }
            let text = std::str::from_utf8(&name)
                .map_err(|_| "the draft model contains an unsafe file".to_owned())?;
            let rel_path = relative.join(text);
            let leaf = CString::new(name.as_slice())
                .map_err(|_| "the draft model contains an unsafe file".to_owned())?;
            let st = lstat_at_fd(fd.as_raw_fd(), &leaf)
                .map_err(|_| "the draft model directory cannot be read".to_owned())?;
            match st.st_mode & libc::S_IFMT {
                libc::S_IFDIR => {
                    self.directories += 1;
                    if self.directories > MAX_DRAFT_DIRECTORIES {
                        return Err("the draft model directory has too many subdirectories".into());
                    }
                    let child = open_directory_fd(fd.as_raw_fd(), &leaf)
                        .map_err(|_| "the draft model directory cannot be read".to_owned())?;
                    let opened_st = fstat_fd(child.as_raw_fd())
                        .map_err(|_| "the draft model directory cannot be read".to_owned())?;
                    if (opened_st.st_dev, opened_st.st_ino) != (st.st_dev, st.st_ino) {
                        return Err("the draft model directory changed during inspection".into());
                    }
                    self.directory(Arc::new(child), &canonical.join(text), &rel_path, depth + 1)?;
                }
                libc::S_IFREG => {
                    self.record_regular(text, rel_path, st.st_size)?;
                }
                libc::S_IFLNK => {
                    // Match checkpoint.rs: resolve each hop against the
                    // directory holding the link through descriptors anchored
                    // at `opened.boundary_fd`; fail closed on escape, loops,
                    // directory symlinks, or > MAX_DRAFT_LINK_HOPS.
                    let mut holder = canonical.to_path_buf();
                    let mut target = read_link_at_fd(fd.as_raw_fd(), &leaf)?;
                    let mut hops = 1;
                    loop {
                        let resolved =
                            normalize_abs(&holder.join(Path::new(OsStr::from_bytes(&target))));
                        let (parent, target_leaf) = self.link_target(&resolved)?;
                        let target_st =
                            lstat_at_fd(parent.as_raw_fd(), &target_leaf).map_err(|_| {
                                "the draft model contains an unsafe symbolic link".to_owned()
                            })?;
                        match target_st.st_mode & libc::S_IFMT {
                            libc::S_IFREG => {
                                self.record_regular(text, rel_path, target_st.st_size)?;
                                break;
                            }
                            libc::S_IFLNK if hops < MAX_DRAFT_LINK_HOPS => {
                                target = read_link_at_fd(parent.as_raw_fd(), &target_leaf)?;
                                holder = resolved
                                    .parent()
                                    .ok_or_else(|| {
                                        "the draft model contains an unsafe symbolic link"
                                            .to_owned()
                                    })?
                                    .to_path_buf();
                                hops += 1;
                            }
                            _ => {
                                return Err(
                                    "the draft model contains an unsafe symbolic link".into()
                                );
                            }
                        }
                    }
                }
                _ => return Err("the draft model contains an unsafe file".into()),
            }
        }
        Ok(())
    }

    fn record_regular(&mut self, name: &str, rel_path: PathBuf, size: i64) -> Result<(), String> {
        self.entries += 1;
        if self.entries > MAX_DRAFT_FILES {
            return Err("the draft model directory has too many files".into());
        }
        if size < 0 {
            return Err("the draft model contains an unsafe file".into());
        }
        if name.to_ascii_lowercase().ends_with(".gguf") {
            self.sizes.insert(rel_path.clone(), size);
            self.files.push(rel_path);
        }
        Ok(())
    }

    fn link_target(&mut self, resolved: &Path) -> Result<(Arc<OwnedFd>, CString), String> {
        let relative = resolved
            .strip_prefix(&self.opened.boundary)
            .map_err(|_| "the draft model contains an unsafe symbolic link".to_owned())?;
        let leaf = relative
            .file_name()
            .ok_or_else(|| "the draft model contains an unsafe symbolic link".to_owned())?;
        let leaf = CString::new(leaf.as_bytes())
            .map_err(|_| "the draft model contains an unsafe symbolic link".to_owned())?;
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        if let Some(fd) = self.targets.get(parent) {
            return Ok((fd.clone(), leaf));
        }
        let mut fd = self.opened.boundary_fd.clone();
        for component in parent.components() {
            let Component::Normal(part) = component else {
                return Err("the draft model contains an unsafe symbolic link".into());
            };
            let name = CString::new(part.as_bytes())
                .map_err(|_| "the draft model contains an unsafe symbolic link".to_owned())?;
            fd = Arc::new(
                open_directory_fd(fd.as_raw_fd(), &name)
                    .map_err(|_| "the draft model contains an unsafe symbolic link".to_owned())?,
            );
        }
        self.directories += 1;
        if self.directories > MAX_DRAFT_DIRECTORIES {
            return Err("the draft model directory has too many subdirectories".into());
        }
        self.targets.insert(parent.to_path_buf(), fd.clone());
        Ok((fd, leaf))
    }
}

fn confined_draft_gguf_candidates(
    confinement_root: &Path,
    draft_dir: &Path,
    outside_root_allowed: bool,
) -> Result<(Vec<GgufCandidate>, BTreeMap<PathBuf, i64>), String> {
    let opened = open_draft_confined(confinement_root, draft_dir, outside_root_allowed)?;
    let mut walker = DraftWalker {
        opened: &opened,
        files: Vec::new(),
        sizes: BTreeMap::new(),
        entries: 0,
        directories: 1,
        targets: BTreeMap::new(),
    };
    walker.directory(opened.draft_fd.clone(), &opened.draft, Path::new(""), 0)?;
    Ok((candidates_from_files(walker.files), walker.sizes))
}

fn candidates_from_files(mut files: Vec<PathBuf>) -> Vec<GgufCandidate> {
    files.sort();
    let mut candidates = Vec::new();
    let mut splits: BTreeMap<(PathBuf, String, u32), BTreeMap<u32, PathBuf>> = BTreeMap::new();
    for file in files.into_iter().filter(|file| !is_projector(file)) {
        let name = file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        match shard_of(name) {
            Some((prefix, index, total)) => {
                let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
                splits
                    .entry((dir, prefix.to_owned(), total))
                    .or_default()
                    .insert(index, file.clone());
            }
            None => candidates.push(GgufCandidate {
                first: file.clone(),
                files: vec![file],
                complete: true,
                has_first: true,
            }),
        }
    }
    for ((dir, prefix, total), shards) in splits {
        let has_first = shards.contains_key(&1);
        let complete = (1..=total).all(|index| shards.contains_key(&index));
        let first = shards
            .get(&1)
            .cloned()
            .unwrap_or_else(|| dir.join(format!("{prefix}-00001-of-{total:05}.gguf")));
        candidates.push(GgufCandidate {
            first,
            files: shards.into_values().collect(),
            complete,
            has_first,
        });
    }
    candidates.sort_by(|a, b| a.first.cmp(&b.first));
    candidates
}

/// The `.gguf` regular files under `root.join(relative)`, `depth` levels
/// down, relative to `root`. Symlinks are followed as the layout reader
/// follows them; an entry that cannot be read is not a candidate.
fn collect_gguf(root: &Path, relative: &Path, depth: u8, files: &mut Vec<PathBuf>) -> Option<()> {
    for entry in std::fs::read_dir(root.join(relative)).ok()? {
        let Ok(entry) = entry else { continue };
        let path = relative.join(entry.file_name());
        let Ok(metadata) = std::fs::metadata(root.join(&path)) else {
            continue;
        };
        if metadata.is_dir() {
            if depth > 0 {
                collect_gguf(root, &path, depth - 1, files);
            }
        } else if metadata.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.to_ascii_lowercase().ends_with(".gguf"))
        {
            files.push(path);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, file: &str, tensors: &[(&str, &[u64], i64)]) -> i64 {
        let mut header = serde_json::Map::new();
        header.insert("__metadata__".into(), serde_json::json!({"format": "pt"}));
        let mut at = 0i64;
        for (name, shape, bytes) in tensors {
            header.insert(
                (*name).into(),
                serde_json::json!({"dtype": "BF16", "shape": shape, "data_offsets": [at, at + bytes]}),
            );
            at += bytes;
        }
        let text = serde_json::to_vec(&Value::Object(header)).unwrap();
        let mut data = (text.len() as u64).to_le_bytes().to_vec();
        data.extend_from_slice(&text);
        data.resize(data.len() + at as usize, 0);
        std::fs::write(dir.join(file), &data).unwrap();
        data.len() as i64
    }

    #[test]
    fn layers_shard_their_projections_and_keep_the_rest_whole() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "model-00001-of-00002.safetensors",
            &[
                ("model.embed_tokens.weight", &[8, 4], 64),
                ("model.layers.0.self_attn.q_proj.weight", &[4, 4], 32),
                ("model.layers.0.input_layernorm.weight", &[4], 8),
                ("model.layers.0.mlp.gate.weight", &[2, 4], 16),
                ("model.layers.0.mlp.experts.0.gate_proj.weight", &[4, 4], 32),
                ("model.layers.0.self_attn.o_proj.bias", &[4], 8),
            ],
        );
        write(
            dir.path(),
            "model-00002-of-00002.safetensors",
            &[
                ("model.layers.1.self_attn.q_proj.weight", &[4, 4], 32),
                (
                    "model.layers.1.self_attn.kv_a_proj_with_mqa.weight",
                    &[2, 4],
                    16,
                ),
                ("model.norm.weight", &[4], 8),
                ("lm_head.weight", &[8, 4], 64),
                ("visual.blocks.0.attn.qkv.weight", &[4, 4], 32),
            ],
        );
        let layout = read_checkpoint_layout(dir.path()).unwrap();
        assert_eq!(
            layout,
            CheckpointLayout {
                sharded_bytes: 32 + 32 + 32,
                layer_count: 2,
                largest_layer_bytes: 64,
            }
        );
    }

    // ADR 0014 amendment A20: the n-gram tables an engine option keeps on disk.
    #[test]
    fn tables_are_found_beside_the_layout() {
        let dir = tempfile::tempdir().unwrap();
        let table = "language_model.model.layers.0.ple.ple_embedding.ngram_embedding";
        let (shard0, shard1, scale) = (
            format!("{table}.shard_0.weight"),
            format!("{table}.shard_1.weight"),
            format!("{table}.weight_scale"),
        );
        write(
            dir.path(),
            "model-00001-of-00002.safetensors",
            &[
                (
                    "language_model.model.layers.0.self_attn.q_proj.weight",
                    &[4, 4],
                    32,
                ),
                (shard0.as_str(), &[8, 4], 200),
                (shard1.as_str(), &[8, 4], 100),
                (scale.as_str(), &[1], 2),
            ],
        );
        write(
            dir.path(),
            "model-00002-of-00002.safetensors",
            &[
                (
                    "language_model.model.layers.1.self_attn.q_proj.weight",
                    &[4, 4],
                    48,
                ),
                (
                    "ple.ple_embedding.ngram_embedding.shard_0.weight",
                    &[8, 4],
                    10,
                ),
            ],
        );
        let (layout, tables) = read_header_facts(dir.path());
        assert_eq!(
            layout,
            Some(CheckpointLayout {
                sharded_bytes: 32 + 300 + 48,
                layer_count: 2,
                largest_layer_bytes: 332,
            })
        );
        assert_eq!(
            tables,
            Some(CheckpointTables {
                bytes: 310,
                count: 2,
                sharded_bytes: 300,
                resident_largest_layer_bytes: 48,
            })
        );
        // A checkpoint without tables has none.
        let plain = tempfile::tempdir().unwrap();
        write(
            plain.path(),
            "model.safetensors",
            &[("model.layers.0.mlp.up_proj.weight", &[4, 4], 32)],
        );
        assert_eq!(read_checkpoint_tables(plain.path()), None);
        assert!(read_checkpoint_layout(plain.path()).is_some());
    }

    #[test]
    fn a_checkpoint_without_safetensors_has_no_layout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pytorch_model.bin"), b"weights").unwrap();
        assert_eq!(read_checkpoint_layout(dir.path()), None);
        std::fs::write(dir.path().join("broken.safetensors"), b"\xff\xff").unwrap();
        assert_eq!(read_checkpoint_layout(dir.path()), None);
    }

    #[test]
    fn layer_names_are_recognized() {
        assert_eq!(
            sharded_layer("model.layers.12.mlp.down_proj.weight", 2).as_deref(),
            Some("model.layers.12")
        );
        assert_eq!(
            sharded_layer("transformer.h.3.attn.c_attn.weight", 2).as_deref(),
            Some("transformer.h.3")
        );
        assert_eq!(
            sharded_layer("backbone.layers.0.mixer.in_proj.weight", 2).as_deref(),
            Some("backbone.layers.0")
        );
        assert!(sharded_layer("model.layers.0.mlp.gate_proj.weight", 2).is_some());
        assert_eq!(sharded_layer("model.layers.0.mlp.gate.weight", 2), None);
        assert_eq!(
            sharded_layer("model.layers.0.post_attention_layernorm.weight", 1),
            None
        );
        assert_eq!(sharded_layer("model.embed_tokens.weight", 2), None);
        assert_eq!(sharded_layer("ple.ngram_embedding.shard_0", 2), None);
    }
}
