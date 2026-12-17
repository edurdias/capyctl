//! ADR 0029 §9: a bounded GGUF header reader. It reads the magic, the
//! version and the metadata key/value pairs of the GGUF file a llama.cpp
//! launch renders, never tensor data, so sizing a deployment reads at most
//! [`MAX_METADATA_BYTES`] of a file that may hold hundreds of gigabytes.
//!
//! The format is llama.cpp 0.6.0's (`ggml/include/gguf.h`,
//! `ggml/src/gguf.cpp`): little-endian, `GGUF`, a `u32` version (2 and 3 are
//! read the same way; 1 is no longer supported and later ones are unknown),
//! a `u64` tensor count, a `u64` key count, then per key a string name, a
//! `u32` type and the value. A string is a `u64` length and its bytes; an
//! array is a `u32` element type, a `u64` count and the elements (arrays of
//! arrays are invalid). Values sizing does not need are skipped: only
//! numbers, booleans, `general.architecture` and short integer arrays (the
//! per-layer counts) are kept; every key's name is kept, since a key's
//! presence alone can say what a model is (`<arch>.ssm.*`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

/// The file's first four bytes.
pub const MAGIC: &[u8; 4] = b"GGUF";
/// The metadata read at most, after the fixed 24-byte preamble.
pub const MAX_METADATA_BYTES: u64 = 64 << 20;
/// The most keys a header may state.
pub const MAX_KEYS: u64 = 1 << 20;
/// The longest string (a key's name or a value).
pub const MAX_STRING_BYTES: u64 = 1 << 20;
/// The most elements of one array.
pub const MAX_ARRAY_ENTRIES: u64 = 1 << 20;
/// The longest integer array kept (a per-layer count; llama.cpp allows 512
/// layers). Longer ones are skipped.
const MAX_KEPT_ARRAY: u64 = 4096;
/// The one string value sizing reads.
pub const ARCHITECTURE_KEY: &str = "general.architecture";
/// The longest architecture name kept.
const MAX_ARCHITECTURE_BYTES: u64 = 256;

const TYPE_UINT8: u32 = 0;
const TYPE_INT8: u32 = 1;
const TYPE_UINT16: u32 = 2;
const TYPE_INT16: u32 = 3;
const TYPE_UINT32: u32 = 4;
const TYPE_INT32: u32 = 5;
const TYPE_FLOAT32: u32 = 6;
const TYPE_BOOL: u32 = 7;
const TYPE_STRING: u32 = 8;
const TYPE_ARRAY: u32 = 9;
const TYPE_UINT64: u32 = 10;
const TYPE_INT64: u32 = 11;
const TYPE_FLOAT64: u32 = 12;

/// Why a header was not read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GgufError {
    #[error("the file cannot be read")]
    Io,
    #[error("the file is not a GGUF file (bad magic)")]
    BadMagic,
    #[error("GGUF version {0} is not read (2 and 3 are)")]
    Version(u32),
    #[error("the GGUF header ends before its metadata does")]
    Truncated,
    #[error("the GGUF header's {0} is past its bound")]
    Bound(&'static str),
    #[error("the GGUF header is malformed: {0}")]
    Malformed(&'static str),
}

/// One kept metadata value.
#[derive(Debug, Clone, PartialEq)]
pub enum GgufValue {
    Uint(u64),
    Int(i64),
    Float(f64),
    Bool(bool),
    String(String),
    /// An array of integers, each widened; negative elements are kept as
    /// `None` so a count read from them is refused rather than wrapped.
    Integers(Vec<Option<u64>>),
}

/// What a GGUF header states that sizing reads.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GgufHeader {
    pub version: u32,
    pub tensor_count: u64,
    /// Every key the header names, kept or not.
    pub keys: BTreeSet<String>,
    values: BTreeMap<String, GgufValue>,
}

impl GgufHeader {
    pub fn value(&self, key: &str) -> Option<&GgufValue> {
        self.values.get(key)
    }

    /// `general.architecture`.
    pub fn architecture(&self) -> Option<&str> {
        match self.values.get(ARCHITECTURE_KEY)? {
            GgufValue::String(name) => Some(name),
            _ => None,
        }
    }

    /// A non-negative integer scalar.
    pub fn uint(&self, key: &str) -> Option<u64> {
        match self.values.get(key)? {
            GgufValue::Uint(value) => Some(*value),
            GgufValue::Int(value) => u64::try_from(*value).ok(),
            _ => None,
        }
    }

    /// A per-layer count, as llama.cpp's `get_key_or_arr` reads it: one
    /// scalar for every layer, or an array of exactly `layers` entries.
    /// `None` when absent, negative or of another length.
    pub fn per_layer(&self, key: &str, layers: usize) -> Option<Vec<u64>> {
        match self.values.get(key)? {
            GgufValue::Integers(values) if values.len() == layers => {
                values.iter().copied().collect()
            }
            GgufValue::Integers(_) => None,
            _ => self.uint(key).map(|value| vec![value; layers]),
        }
    }

    /// Whether the header names `key` or any key below `prefix.`.
    pub fn names_under(&self, prefix: &str) -> bool {
        let dotted = format!("{prefix}.");
        self.keys
            .range(dotted.clone()..)
            .next()
            .is_some_and(|key| key.starts_with(&dotted))
    }
}

/// What a GGUF file's tensor-info table says about lazy PLE/Engram tables and
/// routed MoE expert tensors. Read strictly from the header's tensor-info
/// entries, never tensor data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GgufTensorSummary {
    /// Total tensor bytes of lazy-readable PLE/Engram tables
    /// (`per_layer_token_embd.weight`).
    pub lazy_table_bytes: i64,
    /// Number of lazy-readable PLE/Engram tensors found.
    pub lazy_table_count: u32,
    /// Total tensor bytes of routed MoE expert tensors
    /// (`\.ffn_(up|down|gate|gate_up)_(ch)?exps`).
    pub moe_expert_bytes: i64,
}

/// Maximum number of tensors whose header entries [`read_tensor_summary`] will
/// read in one GGUF shard.
const MAX_TENSORS: u64 = 1 << 20;
/// Maximum tensor rank in GGUF (`GGML_MAX_DIMS` is 4; allow up to 8).
const MAX_TENSOR_DIMS: u32 = 8;

/// `(blck_size, type_size)` for every `ggml_type` enum value from ggml
/// (`ggml.h` / `ggml.c`). Returns `None` for removed or unknown types.
fn ggml_type_layout(ggml_type: u32) -> Option<(u64, u64)> {
    match ggml_type {
        0 => Some((1, 4)),      // F32
        1 => Some((1, 2)),      // F16
        2 => Some((32, 18)),    // Q4_0
        3 => Some((32, 20)),    // Q4_1
        6 => Some((32, 22)),    // Q5_0
        7 => Some((32, 24)),    // Q5_1
        8 => Some((32, 34)),    // Q8_0
        9 => Some((32, 36)),    // Q8_1
        10 => Some((256, 84)),  // Q2_K
        11 => Some((256, 110)), // Q3_K
        12 => Some((256, 144)), // Q4_K
        13 => Some((256, 176)), // Q5_K
        14 => Some((256, 210)), // Q6_K
        15 => Some((256, 292)), // Q8_K
        16 => Some((256, 66)),  // IQ2_XXS
        17 => Some((256, 74)),  // IQ2_XS
        18 => Some((256, 98)),  // IQ3_XXS
        19 => Some((256, 50)),  // IQ1_S
        20 => Some((32, 18)),   // IQ4_NL
        21 => Some((256, 110)), // IQ3_S
        22 => Some((256, 82)),  // IQ2_S
        23 => Some((256, 136)), // IQ4_XS
        24 => Some((1, 1)),     // I8
        25 => Some((1, 2)),     // I16
        26 => Some((1, 4)),     // I32
        27 => Some((1, 8)),     // I64
        28 => Some((1, 8)),     // F64
        29 => Some((256, 56)),  // IQ1_M
        30 => Some((1, 2)),     // BF16
        34 => Some((256, 54)),  // TQ1_0
        35 => Some((256, 66)),  // TQ2_0
        39 => Some((32, 17)),   // MXFP4
        40 => Some((64, 36)),   // NVFP4
        41 => Some((128, 18)),  // Q1_0
        42 => Some((64, 18)),   // Q2_0
        43 => Some((1, 1)),     // F8_E4M3
        143 => Some((128, 28)), // PTQ1_0
        _ => None,
    }
}

fn tensor_nbytes(dims: &[u64], ggml_type: u32) -> Option<i64> {
    let (blck_size, type_size) = ggml_type_layout(ggml_type)?;
    if dims.is_empty() || blck_size == 0 {
        return None;
    }
    let ne0 = dims[0];
    if !ne0.is_multiple_of(blck_size) {
        return None;
    }
    let mut bytes = (ne0 / blck_size).checked_mul(type_size)?;
    for &dim in &dims[1..] {
        bytes = bytes.checked_mul(dim)?;
    }
    i64::try_from(bytes).ok()
}

/// Read the header of the GGUF file at `path`, bounded.
pub fn read_header_file(path: &Path) -> Result<GgufHeader, GgufError> {
    let file = std::fs::File::open(path).map_err(|_| GgufError::Io)?;
    read_header(std::io::BufReader::new(file))
}

/// Read the header and tensor-info table of the GGUF file at `path`, bounded;
/// never reads tensor data.
pub fn read_tensor_summary_file(path: &Path) -> Result<GgufTensorSummary, GgufError> {
    let file = std::fs::File::open(path).map_err(|_| GgufError::Io)?;
    read_tensor_summary(std::io::BufReader::new(file))
}

/// Read a GGUF header and tensor-info table from `source`, bounded.
pub fn read_tensor_summary(source: impl Read) -> Result<GgufTensorSummary, GgufError> {
    let (header, mut reader) = read_header_inner(source)?;
    if header.tensor_count > MAX_TENSORS {
        return Err(GgufError::Bound("tensor count"));
    }
    let mut summary = GgufTensorSummary::default();
    for _ in 0..header.tensor_count {
        let name = reader.string(MAX_STRING_BYTES)?;
        let n_dims = reader.u32()?;
        if n_dims == 0 || n_dims > MAX_TENSOR_DIMS {
            return Err(GgufError::Malformed("tensor dimension count"));
        }
        let mut dims = Vec::with_capacity(n_dims as usize);
        for _ in 0..n_dims {
            dims.push(reader.u64()?);
        }
        let ggml_type = reader.u32()?;
        let _offset = reader.u64()?;
        let is_lazy = keystone_domain::disk_tables::is_gguf_lazy_table_tensor(&name);
        let is_moe = keystone_domain::disk_tables::is_gguf_moe_expert_tensor(&name);
        if is_lazy || is_moe {
            let bytes =
                tensor_nbytes(&dims, ggml_type).ok_or(GgufError::Malformed("tensor byte size"))?;
            if is_lazy {
                summary.lazy_table_bytes = summary
                    .lazy_table_bytes
                    .checked_add(bytes)
                    .ok_or(GgufError::Bound("lazy table size"))?;
                summary.lazy_table_count = summary
                    .lazy_table_count
                    .checked_add(1)
                    .ok_or(GgufError::Bound("lazy table count"))?;
            } else if is_moe {
                summary.moe_expert_bytes = summary
                    .moe_expert_bytes
                    .checked_add(bytes)
                    .ok_or(GgufError::Bound("moe expert size"))?;
            }
        }
    }
    Ok(summary)
}

/// Read a GGUF header from `source`, bounded; stops after the last key.
pub fn read_header(source: impl Read) -> Result<GgufHeader, GgufError> {
    read_header_inner(source).map(|(header, _)| header)
}

fn read_header_inner<R: Read>(source: R) -> Result<(GgufHeader, Bounded<R>), GgufError> {
    let mut reader = Bounded {
        inner: source,
        remaining: 24,
    };
    let mut magic = [0u8; 4];
    reader.fill(&mut magic)?;
    if &magic != MAGIC {
        return Err(GgufError::BadMagic);
    }
    let version = reader.u32()?;
    if !(2..=3).contains(&version) {
        return Err(GgufError::Version(version));
    }
    let tensor_count = reader.u64()?;
    let key_count = reader.u64()?;
    if key_count > MAX_KEYS {
        return Err(GgufError::Bound("key count"));
    }
    reader.remaining = MAX_METADATA_BYTES;
    let mut header = GgufHeader {
        version,
        tensor_count,
        ..GgufHeader::default()
    };
    for _ in 0..key_count {
        let key = reader.string(MAX_STRING_BYTES)?;
        if key.is_empty() {
            return Err(GgufError::Malformed("an empty key"));
        }
        if !header.keys.insert(key.clone()) {
            return Err(GgufError::Malformed("a duplicate key"));
        }
        let kind = reader.u32()?;
        let value = if kind == TYPE_ARRAY {
            let element = reader.u32()?;
            let count = reader.u64()?;
            if count > MAX_ARRAY_ENTRIES {
                return Err(GgufError::Bound("array length"));
            }
            reader.array(element, count)?
        } else if kind == TYPE_STRING {
            let keep = key == ARCHITECTURE_KEY;
            let length = reader.u64()?;
            if length > MAX_STRING_BYTES {
                return Err(GgufError::Bound("string length"));
            }
            if keep && length <= MAX_ARCHITECTURE_BYTES {
                let mut bytes = vec![0u8; length as usize];
                reader.fill(&mut bytes)?;
                String::from_utf8(bytes).ok().map(GgufValue::String)
            } else {
                reader.skip(length)?;
                None
            }
        } else {
            Some(reader.scalar(kind)?)
        };
        if let Some(value) = value {
            header.values.insert(key, value);
        }
    }
    Ok((header, reader))
}

/// A reader that refuses to read past `remaining` bytes.
struct Bounded<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Bounded<R> {
    fn take(&mut self, length: u64) -> Result<(), GgufError> {
        self.remaining = self
            .remaining
            .checked_sub(length)
            .ok_or(GgufError::Bound("metadata size"))?;
        Ok(())
    }

    fn fill(&mut self, buffer: &mut [u8]) -> Result<(), GgufError> {
        self.take(buffer.len() as u64)?;
        self.inner.read_exact(buffer).map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                GgufError::Truncated
            } else {
                GgufError::Io
            }
        })
    }

    fn skip(&mut self, length: u64) -> Result<(), GgufError> {
        self.take(length)?;
        let copied = std::io::copy(&mut (&mut self.inner).take(length), &mut std::io::sink())
            .map_err(|_| GgufError::Io)?;
        if copied == length {
            Ok(())
        } else {
            Err(GgufError::Truncated)
        }
    }

    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], GgufError> {
        let mut buffer = [0u8; N];
        self.fill(&mut buffer)?;
        Ok(buffer)
    }

    fn u32(&mut self) -> Result<u32, GgufError> {
        self.bytes().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, GgufError> {
        self.bytes().map(u64::from_le_bytes)
    }

    fn string(&mut self, bound: u64) -> Result<String, GgufError> {
        let length = self.u64()?;
        if length > bound {
            return Err(GgufError::Bound("string length"));
        }
        let mut bytes = vec![0u8; length as usize];
        self.fill(&mut bytes)?;
        String::from_utf8(bytes).map_err(|_| GgufError::Malformed("a key that is not UTF-8"))
    }

    /// One scalar of type `kind`.
    fn scalar(&mut self, kind: u32) -> Result<GgufValue, GgufError> {
        Ok(match kind {
            TYPE_UINT8 => GgufValue::Uint(u64::from(self.bytes::<1>()?[0])),
            TYPE_INT8 => GgufValue::Int(i64::from(i8::from_le_bytes(self.bytes()?))),
            TYPE_UINT16 => GgufValue::Uint(u64::from(u16::from_le_bytes(self.bytes()?))),
            TYPE_INT16 => GgufValue::Int(i64::from(i16::from_le_bytes(self.bytes()?))),
            TYPE_UINT32 => GgufValue::Uint(u64::from(self.u32()?)),
            TYPE_INT32 => GgufValue::Int(i64::from(i32::from_le_bytes(self.bytes()?))),
            TYPE_FLOAT32 => GgufValue::Float(f64::from(f32::from_le_bytes(self.bytes()?))),
            TYPE_BOOL => GgufValue::Bool(self.bytes::<1>()?[0] != 0),
            TYPE_UINT64 => GgufValue::Uint(self.u64()?),
            TYPE_INT64 => GgufValue::Int(i64::from_le_bytes(self.bytes()?)),
            TYPE_FLOAT64 => GgufValue::Float(f64::from_le_bytes(self.bytes()?)),
            _ => return Err(GgufError::Malformed("an unknown value type")),
        })
    }

    /// An array of `count` elements of type `element`: integers kept when
    /// short, everything else skipped.
    fn array(&mut self, element: u32, count: u64) -> Result<Option<GgufValue>, GgufError> {
        let width = match element {
            TYPE_UINT8 | TYPE_INT8 | TYPE_BOOL => 1,
            TYPE_UINT16 | TYPE_INT16 => 2,
            TYPE_UINT32 | TYPE_INT32 | TYPE_FLOAT32 => 4,
            TYPE_UINT64 | TYPE_INT64 | TYPE_FLOAT64 => 8,
            TYPE_STRING => {
                for _ in 0..count {
                    let length = self.u64()?;
                    if length > MAX_STRING_BYTES {
                        return Err(GgufError::Bound("string length"));
                    }
                    self.skip(length)?;
                }
                return Ok(None);
            }
            TYPE_ARRAY => return Err(GgufError::Malformed("an array of arrays")),
            _ => return Err(GgufError::Malformed("an unknown array type")),
        };
        let integer = !matches!(element, TYPE_FLOAT32 | TYPE_FLOAT64 | TYPE_BOOL);
        if !integer || count > MAX_KEPT_ARRAY {
            self.skip(count * width)?;
            return Ok(None);
        }
        let mut values = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let value = match self.scalar(element)? {
                GgufValue::Uint(value) => Some(value),
                GgufValue::Int(value) => u64::try_from(value).ok(),
                _ => None,
            };
            values.push(value);
        }
        Ok(Some(GgufValue::Integers(values)))
    }
}
