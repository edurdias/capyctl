//! ADR 0029 §9: the GGUF header reader and the memory request Keystone derives
//! for a llama.cpp deployment from it. Synthetic headers written by the
//! tests, no tensor data. CPU tests only; none of this qualifies llama.cpp
//! (only the live rows LC1–LC6 do), and the KV figures still need the live
//! check against llama.cpp's own startup log (design note, live check 3).

use std::io::Read;
use std::path::Path;

use keystone_config::context_fit::llamacpp::{
    derivation_refusal, kv_cache_bytes, kv_of_header, measure, LlamacppFiles,
};
use keystone_config::effective::{
    checkpoint_location, decode_effective_snapshot, resolve_effective,
    resolve_effective_with_checkpoint, resolve_snapshot_with_checkpoint, unified_margin,
    CheckpointFacts, EffectiveDeployment, ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES,
    ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES,
};
use keystone_config::engine_policy::Engine;
use keystone_config::gguf::{read_header, read_header_file, GgufError, GgufValue};
use keystone_config::ConfigErrorCode;
use keystone_domain::gguf::{GgufFacts, GgufKv, GgufKvRefusal, GgufKvShape};
use keystone_domain::launch::{LaunchSettings, LlamacppGpuLayers};
use serde_json::{json, Value};

const GIB: i64 = 1 << 30;

/// One metadata value of a synthetic header.
enum V {
    U32(u32),
    U64(u64),
    I32(i32),
    F32(f32),
    Bool(bool),
    Str(String),
    U32s(Vec<u32>),
    I32s(Vec<i32>),
    Strs(Vec<String>),
}

fn string(out: &mut Vec<u8>, text: &str) {
    out.extend((text.len() as u64).to_le_bytes());
    out.extend(text.as_bytes());
}

fn value(out: &mut Vec<u8>, value: &V) {
    let scalar = |out: &mut Vec<u8>, kind: u32, bytes: &[u8]| {
        out.extend(kind.to_le_bytes());
        out.extend(bytes);
    };
    let array = |out: &mut Vec<u8>, element: u32, count: usize| {
        out.extend(9u32.to_le_bytes());
        out.extend(element.to_le_bytes());
        out.extend((count as u64).to_le_bytes());
    };
    match value {
        V::U32(v) => scalar(out, 4, &v.to_le_bytes()),
        V::U64(v) => scalar(out, 10, &v.to_le_bytes()),
        V::I32(v) => scalar(out, 5, &v.to_le_bytes()),
        V::F32(v) => scalar(out, 6, &v.to_le_bytes()),
        V::Bool(v) => scalar(out, 7, &[u8::from(*v)]),
        V::Str(text) => {
            out.extend(8u32.to_le_bytes());
            string(out, text);
        }
        V::U32s(values) => {
            array(out, 4, values.len());
            values.iter().for_each(|v| out.extend(v.to_le_bytes()));
        }
        V::I32s(values) => {
            array(out, 5, values.len());
            values.iter().for_each(|v| out.extend(v.to_le_bytes()));
        }
        V::Strs(values) => {
            array(out, 8, values.len());
            values.iter().for_each(|text| string(out, text));
        }
    }
}

/// A GGUF file's header: magic, `version`, a tensor count and `keys`.
fn header(version: u32, keys: &[(&str, V)]) -> Vec<u8> {
    let mut out = b"GGUF".to_vec();
    out.extend(version.to_le_bytes());
    out.extend(291u64.to_le_bytes());
    out.extend((keys.len() as u64).to_le_bytes());
    for (key, v) in keys {
        string(&mut out, key);
        value(&mut out, v);
    }
    out
}

/// A llama-family model: `layers` blocks of 32 heads and `kv_heads` KV
/// heads 128 wide, trained at 32768 tokens.
fn llama(layers: u32, kv_heads: V) -> Vec<(&'static str, V)> {
    vec![
        ("general.architecture", V::Str("llama".into())),
        ("general.name", V::Str("Synthetic".into())),
        ("general.quantization_version", V::U64(2)),
        ("general.file_type", V::I32(15)),
        ("llama.context_length", V::U32(32768)),
        ("llama.embedding_length", V::U32(4096)),
        ("llama.block_count", V::U32(layers)),
        ("llama.attention.head_count", V::U32(32)),
        ("llama.attention.head_count_kv", kv_heads),
        ("llama.attention.key_length", V::U32(128)),
        ("llama.attention.value_length", V::U32(128)),
        ("llama.rope.freq_base", V::F32(500000.0)),
        ("tokenizer.ggml.add_bos_token", V::Bool(true)),
        (
            "tokenizer.ggml.tokens",
            V::Strs((0..5000).map(|i| format!("tok{i}")).collect()),
        ),
        ("tokenizer.ggml.token_type", V::I32s(vec![1; 5000])),
    ]
}

fn shape_of(bytes: &[u8]) -> (Option<u32>, GgufKv) {
    kv_of_header(&read_header(bytes).unwrap())
}

fn attention(layers: u32, k: u64, v: u64, padded: u64) -> GgufKv {
    GgufKv::Attention(GgufKvShape {
        layers,
        k_values: k,
        v_values: v,
        v_values_padded: padded,
    })
}

// T42 (ADR 0029 §9): the reader returns the keys of a llama-family header,
// version 2 or 3, with the per-layer counts kept and the tokenizer skipped,
// and stops at the end of the metadata.
#[test]
fn the_reader_returns_a_llama_header() {
    for version in [2, 3] {
        let mut bytes = header(version, &llama(48, V::U32(4)));
        // Tensor descriptions and data follow; nothing past the metadata is read.
        bytes.extend(vec![0xAB; 4096]);
        let read = read_header(bytes.as_slice()).unwrap();
        assert_eq!(read.version, version);
        assert_eq!(read.tensor_count, 291);
        assert_eq!(read.architecture(), Some("llama"));
        assert_eq!(read.uint("llama.block_count"), Some(48));
        assert_eq!(
            read.per_layer("llama.attention.head_count_kv", 48),
            Some(vec![4; 48])
        );
        assert_eq!(
            read.value("llama.rope.freq_base"),
            Some(&GgufValue::Float(500000.0))
        );
        assert!(read.keys.contains("tokenizer.ggml.tokens"));
        assert_eq!(read.value("tokenizer.ggml.tokens"), None);
        assert_eq!(read.value("general.name"), None);
        assert_eq!(read.uint("general.quantization_version"), Some(2));
        assert_eq!(read.uint("general.file_type"), Some(15));
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.gguf");
    std::fs::write(&path, header(3, &llama(48, V::U32(4)))).unwrap();
    assert_eq!(
        read_header_file(&path).unwrap().architecture(),
        Some("llama")
    );
    assert_eq!(
        read_header_file(&dir.path().join("absent.gguf")),
        Err(GgufError::Io)
    );
}

/// A stream of `prefix` followed by `keys` arrays of `entries` u64 zeros,
/// produced as it is read.
fn huge(prefix: Vec<u8>, keys: usize, entries: u64) -> impl Read {
    let mut stream: Box<dyn Read> = Box::new(std::io::Cursor::new(prefix));
    for index in 0..keys {
        let mut key = Vec::new();
        string(&mut key, &format!("big.{index}"));
        key.extend(9u32.to_le_bytes());
        key.extend(10u32.to_le_bytes());
        key.extend(entries.to_le_bytes());
        stream = Box::new(
            stream
                .chain(std::io::Cursor::new(key))
                .chain(std::io::repeat(0).take(entries * 8)),
        );
    }
    stream
}

// T42 (ADR 0029 §9): a bad magic, a version other than 2 or 3, a truncated
// file and metadata past each bound are refused.
#[test]
fn the_reader_refuses_what_it_cannot_read() {
    let good = header(3, &llama(4, V::U32(4)));
    let mut bad_magic = good.clone();
    bad_magic[..4].copy_from_slice(b"GGML");
    assert_eq!(read_header(bad_magic.as_slice()), Err(GgufError::BadMagic));
    for version in [0, 1, 4] {
        let mut other = good.clone();
        other[4..8].copy_from_slice(&u32::to_le_bytes(version));
        assert_eq!(
            read_header(other.as_slice()),
            Err(GgufError::Version(version))
        );
    }
    for cut in [3, 20, 30, good.len() - 1] {
        assert_eq!(
            read_header(&good[..cut]),
            Err(GgufError::Truncated),
            "cut at {cut}"
        );
    }
    // The key count.
    let mut keys = good.clone();
    keys[16..24].copy_from_slice(&((1u64 << 20) + 1).to_le_bytes());
    assert_eq!(
        read_header(keys.as_slice()),
        Err(GgufError::Bound("key count"))
    );
    // A string longer than 1 MiB.
    let long = header(3, &[("general.name", V::Str("x".repeat((1 << 20) + 1)))]);
    assert_eq!(
        read_header(long.as_slice()),
        Err(GgufError::Bound("string length"))
    );
    // An array of more than 1 048 576 entries.
    let mut prefix = b"GGUF".to_vec();
    prefix.extend(3u32.to_le_bytes());
    prefix.extend(0u64.to_le_bytes());
    prefix.extend(1u64.to_le_bytes());
    assert_eq!(
        read_header(huge(prefix.clone(), 1, (1 << 20) + 1)).err(),
        Some(GgufError::Bound("array length"))
    );
    // More than 64 MiB of metadata: nine arrays of 8 MiB, never held.
    prefix[16..24].copy_from_slice(&9u64.to_le_bytes());
    assert_eq!(
        read_header(huge(prefix, 9, 1 << 20)).err(),
        Some(GgufError::Bound("metadata size"))
    );
    // A duplicate key and an array of arrays are malformed.
    let duplicate = header(3, &[("a", V::U32(1)), ("a", V::U32(2))]);
    assert!(matches!(
        read_header(duplicate.as_slice()),
        Err(GgufError::Malformed(_))
    ));
    let mut nested = header(3, &[]);
    nested[16..24].copy_from_slice(&1u64.to_le_bytes());
    string(&mut nested, "nested");
    nested.extend(9u32.to_le_bytes());
    nested.extend(9u32.to_le_bytes());
    nested.extend(1u64.to_le_bytes());
    assert!(matches!(
        read_header(nested.as_slice()),
        Err(GgufError::Malformed(_))
    ));
}

// T42 (ADR 0029 §9, plan L4): the KV of a 48-layer, 4-KV-head, 128-wide
// model at 32768 tokens and 4 slots in f16 is 4 × 32768 × 48 × 4 × (128 × 2
// + 128 × 2) bytes; q8_0 takes 34 bytes per 32 values; a per-layer
// head_count_kv is summed; the widths fall back to embedding_length /
// head_count; MTP layers are not the main context's.
#[test]
fn the_kv_cache_follows_the_formula() {
    let (trained, kv) = shape_of(&header(3, &llama(48, V::U32(4))));
    assert_eq!(trained, Some(32768));
    let values = 48 * 4 * 128;
    assert_eq!(kv, attention(48, values, values, values));
    let GgufKv::Attention(shape) = kv else {
        unreachable!()
    };
    assert_eq!(
        kv_cache_bytes(&shape, 32768, 4, "f16", false),
        Some(4 * 32768 * 48 * 4 * (128 * 2 + 128 * 2))
    );
    assert_eq!(
        kv_cache_bytes(&shape, 32768, 4, "q8_0", false),
        Some(4 * 32768 * 2 * (48 * 4 * 128 / 32 * 34))
    );
    assert_eq!(
        kv_cache_bytes(&shape, 32768, 4, "f32", false),
        Some(4 * 32768 * 48 * 4 * (128 * 4 + 128 * 4))
    );
    // T42: v1.0.0's FP8 cache stores one byte per scalar (ggml.c).
    assert_eq!(
        kv_cache_bytes(&shape, 32768, 4, "f8_e4m3", false),
        Some(4 * 32768 * 48 * 4 * (128 + 128))
    );
    // Each slot's window is padded to 256 cells: 15000 tokens hold 15104.
    assert_eq!(
        kv_cache_bytes(&shape, 15000, 4, "f16", false),
        Some(4 * 15104 * 48 * 4 * 512)
    );
    assert_eq!(kv_cache_bytes(&shape, 32768, 4, "fp8", false), None);

    // One count per layer, summed: 24 layers of 8 KV heads, 24 of 2.
    let per_layer: Vec<u32> = (0..48)
        .map(|layer| if layer < 24 { 8 } else { 2 })
        .collect();
    let (_, kv) = shape_of(&header(3, &llama(48, V::U32s(per_layer))));
    let summed = (24 * 8 + 24 * 2) * 128;
    // Without flash attention llama.cpp pads every V row to the widest.
    assert_eq!(kv, attention(48, summed, summed, 48 * 8 * 128));
    let GgufKv::Attention(shape) = kv else {
        unreachable!()
    };
    assert_eq!(
        kv_cache_bytes(&shape, 8192, 1, "f16", true),
        Some(8192 * (summed as i64) * 2 * 2)
    );
    assert_eq!(
        kv_cache_bytes(&shape, 8192, 1, "f16", false),
        Some(8192 * ((summed as i64) * 2 + 48 * 8 * 128 * 2))
    );
    // An array of another length is unreadable.
    let (_, kv) = shape_of(&header(3, &llama(48, V::U32s(vec![8; 47]))));
    assert_eq!(kv, GgufKv::Refused(GgufKvRefusal::Unreadable));

    // No key or value length: embedding_length / head_count (4096 / 32).
    let fallback: Vec<_> = llama(32, V::U32(8))
        .into_iter()
        .filter(|(key, _)| {
            !matches!(
                *key,
                "llama.attention.key_length" | "llama.attention.value_length"
            )
        })
        .collect();
    let (_, kv) = shape_of(&header(3, &fallback));
    assert_eq!(kv, attention(32, 32 * 8 * 128, 32 * 8 * 128, 32 * 8 * 128));
    // KV heads default to the heads.
    let no_kv: Vec<_> = llama(2, V::U32(0))
        .into_iter()
        .filter(|(key, _)| *key != "llama.attention.head_count_kv")
        .collect();
    let (_, kv) = shape_of(&header(3, &no_kv));
    assert_eq!(kv, attention(2, 2 * 32 * 128, 2 * 32 * 128, 2 * 32 * 128));
    // The MTP layer of a 49-block model keeps its cache in the MTP context.
    let mut mtp = llama(49, V::U32(4));
    mtp.push(("llama.nextn_predict_layers", V::U32(1)));
    let (_, kv) = shape_of(&header(3, &mtp));
    assert_eq!(kv, attention(48, values, values, values));
}

// T42 (ADR 0029 §9): sliding-window, recurrent (`ssm.*`), hybrid
// (`full_attention_interval`), MLA (`kv_lora_rank`) and other cache layouts
// are named, never derived.
#[test]
fn headers_with_another_cache_layout_are_refused() {
    use GgufKvRefusal::*;
    let with = |arch: &str, extra: Vec<(&'static str, V)>| {
        let mut keys: Vec<(String, V)> = llama(4, V::U32(4))
            .into_iter()
            .map(|(key, v)| (key.replace("llama.", &format!("{arch}.")), v))
            .collect();
        keys[0].1 = V::Str(arch.into());
        keys.extend(
            extra
                .into_iter()
                .map(|(key, v)| (key.replace("llama.", &format!("{arch}.")), v)),
        );
        let keys: Vec<(&str, V)> = keys.iter().map(|(k, v)| (k.as_str(), clone(v))).collect();
        shape_of(&header(3, &keys)).1
    };
    for (arch, extra, refusal) in [
        (
            "llama",
            vec![("llama.attention.sliding_window", V::U32(4096))],
            SlidingWindow,
        ),
        (
            "llama",
            vec![("llama.attention.sliding_window_pattern", V::U32(4))],
            SlidingWindow,
        ),
        ("gemma2", vec![], SlidingWindow),
        ("gpt-oss", vec![], SlidingWindow),
        ("llama4", vec![], SlidingWindow),
        (
            "llama",
            vec![("llama.ssm.state_size", V::U32(16))],
            Recurrent,
        ),
        ("mamba2", vec![], Recurrent),
        ("rwkv7", vec![], Recurrent),
        (
            "llama",
            vec![("llama.full_attention_interval", V::U32(4))],
            Hybrid,
        ),
        ("qwen35", vec![], Hybrid),
        ("nemotron_h", vec![], Hybrid),
        (
            "deepseek2",
            vec![("llama.attention.kv_lora_rank", V::U32(512))],
            Mla,
        ),
        ("bert", vec![], Layout),
        ("clip", vec![], Layout),
        (
            "llama",
            vec![("llama.attention.indexer.head_count", V::U32(4))],
            Layout,
        ),
    ] {
        assert_eq!(
            with(arch, extra),
            GgufKv::Refused(refusal),
            "{arch} {refusal:?}"
        );
    }
    // A window of 0 is no window: llama4 then has full attention.
    assert!(matches!(
        with(
            "llama4",
            vec![("llama.attention.sliding_window", V::U32(0))]
        ),
        GgufKv::Attention(_)
    ));
    assert!(matches!(
        with("llama", vec![("llama.attention.sliding_window", V::U32(0))]),
        GgufKv::Attention(_)
    ));
    // No architecture, or no layers: nothing to derive from.
    let no_arch: Vec<_> = llama(4, V::U32(4)).into_iter().skip(1).collect();
    assert_eq!(
        shape_of(&header(3, &no_arch)),
        (None, GgufKv::Refused(Unreadable))
    );
    let no_blocks: Vec<_> = llama(4, V::U32(4))
        .into_iter()
        .filter(|(key, _)| *key != "llama.block_count")
        .collect();
    assert_eq!(
        shape_of(&header(3, &no_blocks)).1,
        GgufKv::Refused(Unreadable)
    );
}

fn clone(value: &V) -> V {
    match value {
        V::U32(v) => V::U32(*v),
        V::U64(v) => V::U64(*v),
        V::I32(v) => V::I32(*v),
        V::F32(v) => V::F32(*v),
        V::Bool(v) => V::Bool(*v),
        V::Str(v) => V::Str(v.clone()),
        V::U32s(v) => V::U32s(v.clone()),
        V::I32s(v) => V::I32s(v.clone()),
        V::Strs(v) => V::Strs(v.clone()),
    }
}

fn write(path: &Path, bytes: &[u8], total: u64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let file = std::fs::File::create(path).unwrap();
    use std::io::Write;
    (&file).write_all(bytes).unwrap();
    file.set_len(total).unwrap();
}

// T42 (ADR 0029 §8, §9, ADR 0014 amendment A6): the weights a launch loads
// are the rendered GGUF and all its shards, the projector and a draft model in
// an approved path with all its shards, not every GGUF in the checkpoint; the
// header is the first shard's. A draft that cannot be counted (outside the
// approved paths, a shard missing, a set named by a later shard) is refused,
// never dropped; several models without `gguf_file`, or an unreadable header,
// are named.
#[test]
fn the_measured_weights_are_what_the_launch_loads() {
    let root = tempfile::tempdir().unwrap();
    let checkpoint = root.path().join("model");
    let first = header(3, &llama(48, V::U32(4)));
    // Tensor data follows the header; the file is sized past it.
    write(
        &checkpoint.join("Q4/m-00001-of-00002.gguf"),
        &first,
        400_000,
    );
    write(&checkpoint.join("Q4/m-00002-of-00002.gguf"), b"", 3000);
    write(&checkpoint.join("mmproj-F16.gguf"), b"GGUF", 500);
    let drafts = root.path().join("drafts");
    write(&drafts.join("d.gguf"), b"GGUF", 70);
    write(&root.path().join("elsewhere/d.gguf"), b"GGUF", 9);
    let files = |gguf: Option<&str>, mmproj: Option<&str>, draft: &Path| {
        LlamacppFiles::new(
            gguf.map(str::to_owned),
            mmproj.map(str::to_owned),
            &["--model-draft".to_owned(), draft.display().to_string()],
            &[drafts.display().to_string()],
        )
    };
    let bare = |gguf: Option<&str>, mmproj: Option<&str>| {
        LlamacppFiles::new(gguf.map(str::to_owned), mmproj.map(str::to_owned), &[], &[])
    };
    let facts = measure(
        &checkpoint,
        &files(None, Some("mmproj-F16.gguf"), &drafts.join("d.gguf")),
    );
    let values = 48 * 4 * 128;
    assert_eq!(
        facts,
        GgufFacts {
            weights_bytes: 400_000 + 3000 + 500 + 70,
            training_context: Some(32768),
            kv: attention(48, values, values, values),
        }
    );
    let outside = measure(
        &checkpoint,
        &files(None, None, &root.path().join("elsewhere/d.gguf")),
    );
    assert_eq!(
        outside,
        GgufFacts {
            weights_bytes: 0,
            training_context: None,
            kv: GgufKv::Refused(GgufKvRefusal::Draft),
        }
    );
    // A split draft counts every shard llama.cpp loads (found by review: only
    // the first shard was counted).
    write(&drafts.join("s-00001-of-00003.gguf"), b"GGUF", 70);
    write(&drafts.join("s-00002-of-00003.gguf"), b"", 700);
    write(&drafts.join("s-00003-of-00003.gguf"), b"", 7000);
    let split = measure(
        &checkpoint,
        &files(None, None, &drafts.join("s-00001-of-00003.gguf")),
    );
    assert_eq!(split.weights_bytes, 403_000 + 70 + 700 + 7000);
    // A set named by a later shard, a missing shard, and a shard that leaves
    // the approved paths through a symlink are refused.
    let later = measure(
        &checkpoint,
        &files(None, None, &drafts.join("s-00002-of-00003.gguf")),
    );
    assert_eq!(later.kv, GgufKv::Refused(GgufKvRefusal::Draft));
    std::fs::remove_file(drafts.join("s-00003-of-00003.gguf")).unwrap();
    let incomplete = measure(
        &checkpoint,
        &files(None, None, &drafts.join("s-00001-of-00003.gguf")),
    );
    assert_eq!(incomplete.kv, GgufKv::Refused(GgufKvRefusal::Draft));
    std::os::unix::fs::symlink(
        root.path().join("elsewhere/d.gguf"),
        drafts.join("s-00003-of-00003.gguf"),
    )
    .unwrap();
    let escaped = measure(
        &checkpoint,
        &files(None, None, &drafts.join("s-00001-of-00003.gguf")),
    );
    assert_eq!(escaped.kv, GgufKv::Refused(GgufKvRefusal::Draft));
    // A second quantization: one must be named.
    write(&checkpoint.join("m-Q8_0.gguf"), &first, 800_000);
    let several = measure(&checkpoint, &bare(None, None));
    assert_eq!(several.kv, GgufKv::Refused(GgufKvRefusal::NoModel));
    assert_eq!(several.weights_bytes, 0);
    let named = measure(&checkpoint, &bare(Some("m-Q8_0.gguf"), None));
    assert_eq!(named.weights_bytes, 800_000);
    // A projector that is not there.
    let missing = measure(&checkpoint, &bare(Some("m-Q8_0.gguf"), Some("absent.gguf")));
    assert_eq!(missing.kv, GgufKv::Refused(GgufKvRefusal::NoModel));
    // A model whose header is not GGUF.
    write(&checkpoint.join("broken.gguf"), b"not a header", 100);
    let broken = measure(&checkpoint, &bare(Some("broken.gguf"), None));
    assert_eq!(
        broken,
        GgufFacts {
            weights_bytes: 100,
            training_context: None,
            kv: GgufKv::Refused(GgufKvRefusal::Unreadable),
        }
    );
}

/// The lab host with a llama.cpp profile, and a deployment that states no
/// memory: 8192 tokens in 4 slots on the unified pool.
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
    profile["security"]["approved_options"] = json!(["--model-draft"]);
    deployment["residency"] = "restart_only".into();
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["engine_config"] = json!({"context_length": 8192});
    (deployment, host)
}

/// A discrete host: host RAM in `system`, the card in `gpu0` (14848 MiB).
fn discrete(host: &mut Value) {
    host["resource_policy"]["domains"] = json!({
        "system": {"memory": "distinct", "managed_limit": "24GiB", "free_reserve": "8GiB",
                   "parked_limit": "12GiB", "host_kv_limit": "4GiB"},
        "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "14848MiB",
                 "free_reserve": "1536MiB", "parked_limit": "2GiB"}
    });
    host["resource_policy"]["devices"] = json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
}

/// 32 layers of 8 KV heads 128 wide (128 KiB per token in f16), trained at
/// 32768 tokens, `weights` loaded, beside a checkpoint of `whole` bytes.
fn facts(whole: i64, weights: i64, kv: GgufKv) -> CheckpointFacts {
    CheckpointFacts {
        weights_bytes: Some(whole),
        gguf: Some(GgufFacts {
            weights_bytes: weights,
            training_context: Some(32768),
            kv,
        }),
        ..CheckpointFacts::default()
    }
}

fn dense() -> GgufKv {
    let values = 32 * 8 * 128;
    attention(32, values, values, values)
}

/// 4 slots × 8192 tokens × 128 KiB.
const KV: i64 = 4 * GIB;

fn memory(effective: &EffectiveDeployment) -> &keystone_domain::launch::MemoryRequest {
    match &effective.engine_config {
        LaunchSettings::Llamacpp(settings) => &settings.memory,
        other => panic!("llama.cpp settings, not {other:?}"),
    }
}

fn phase_bytes(effective: &EffectiveDeployment) -> [Vec<i64>; 5] {
    let r = &effective.resources;
    [&r.cold, &r.ready, &r.parking, &r.parked, &r.wake]
        .map(|phase| phase.allocations.iter().map(|a| a.bytes).collect())
}

// T42 T26 (ADR 0029 §9, ADR 0014 §5, A18, ADR 0019 §3): the derived request
// is the loaded weights + the KV + the margin. Unified memory: the margin
// grows with the weights; a discrete GPU: weights x 1.10 + KV on the card and
// the engine's host RAM beside it. Cold, Ready, parking and wake are the
// request, parked nothing. The whole checkpoint (a second quantization
// beside the rendered one) is what a plan names; the snapshot re-derives.
#[test]
fn the_derived_request_is_weights_kv_and_margin() {
    let (deployment, mut host) = fixture();
    let (whole, weights) = (12 * GIB, 5 * GIB);
    let effective =
        resolve_effective_with_checkpoint(&deployment, &host, facts(whole, weights, dense()))
            .unwrap();
    let memory = memory(&effective);
    let margin = unified_margin(Engine::Llamacpp, Some(weights));
    assert_eq!(memory.kv_cache_bytes, KV);
    assert_eq!(memory.weights_bytes, Some(weights));
    assert_eq!(memory.request_bytes, weights + KV + margin);
    assert_eq!(memory.startup_bytes, Some(memory.request_bytes));
    assert_eq!(memory.checkpoint_weights_bytes(), Some(whole));
    let charged = memory.request_bytes + ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES;
    assert_eq!(
        phase_bytes(&effective),
        [
            vec![charged],
            vec![charged],
            vec![charged],
            vec![0],
            vec![charged]
        ]
    );
    let text = serde_json::to_string(&effective).unwrap();
    assert!(
        text.contains("\"gguf\":{\"checkpoint_weights_bytes\""),
        "{text}"
    );
    assert_eq!(decode_effective_snapshot(&text).unwrap(), effective);
    // A re-measurement re-derives the request from the new facts.
    let larger = resolve_snapshot_with_checkpoint(&text, facts(whole, 6 * GIB, dense())).unwrap();
    assert_eq!(
        memory_of(&larger),
        6 * GIB + KV + unified_margin(Engine::Llamacpp, Some(6 * GIB))
    );

    discrete(&mut host);
    let effective =
        resolve_effective_with_checkpoint(&deployment, &host, facts(whole, weights, dense()))
            .unwrap();
    let request = weights / 100 * 110 + KV;
    assert_eq!(memory_of(&effective), request);
    let card = request + ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES;
    let ram = ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES;
    assert_eq!(
        phase_bytes(&effective),
        [
            vec![card, ram],
            vec![card, ram],
            vec![card, ram],
            vec![0, 0],
            vec![card, ram]
        ]
    );
    let text = serde_json::to_string(&effective).unwrap();
    assert_eq!(decode_effective_snapshot(&text).unwrap(), effective);
}

fn memory_of(effective: &EffectiveDeployment) -> i64 {
    memory(effective).request_bytes
}

// T42 (ADR 0029 §9, ADR 0014 §7): unmeasured, the deployment is accepted
// provisional with a pending header and re-resolved once a host measured it.
#[test]
fn an_unmeasured_deployment_is_provisional() {
    let (deployment, host) = fixture();
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::NotMaterializable);
    assert!(error.path.starts_with("engine_config.memory"), "{error}");
    let provisional =
        resolve_effective_with_checkpoint(&deployment, &host, CheckpointFacts::provisional())
            .unwrap();
    let text = serde_json::to_string(&provisional).unwrap();
    assert_eq!(decode_effective_snapshot(&text).unwrap(), provisional);
    let measured =
        resolve_snapshot_with_checkpoint(&text, facts(7 * GIB, 5 * GIB, dense())).unwrap();
    assert_eq!(memory(&measured).kv_cache_bytes, KV);
    assert_eq!(memory(&measured).checkpoint_weights_bytes(), Some(7 * GIB));
    // Facts from a host that read no header are not derived from.
    let error = resolve_effective_with_checkpoint(
        &deployment,
        &host,
        CheckpointFacts {
            weights_bytes: Some(GIB),
            ..CheckpointFacts::default()
        },
    )
    .unwrap_err();
    assert_eq!(error.path, "engine_config.memory.kv_cache");
}

fn refused(error: &keystone_config::ConfigError) {
    assert_eq!(error.code, ConfigErrorCode::MissingRequired, "{error}");
    assert_eq!(error.path, "engine_config.memory.kv_cache", "{error}");
    assert!(
        error.detail.contains("engine_config.memory.kv_cache")
            && error.detail.contains("resources"),
        "{error}"
    );
}

// T42 T26 (ADR 0029 §9, SPEC §7.2): unsupported headers and non-placement
// options retain their derivation refusals. Placement without a budget fails
// before a pending header; a declared budget keeps its existing acceptance.
#[test]
fn derivation_is_refused_where_the_cache_is_not_derivable() {
    use GgufKvRefusal::*;
    let (deployment, host) = fixture();
    for refusal in [SlidingWindow, Recurrent, Hybrid, Mla, Layout, Unreadable] {
        let error = resolve_effective_with_checkpoint(
            &deployment,
            &host,
            facts(8 * GIB, 5 * GIB, GgufKv::Refused(refusal)),
        )
        .unwrap_err();
        refused(&error);
        assert!(error.detail.contains(refusal.reason()), "{error}");
    }
    // Weights the host could not measure size nothing, declared or not.
    let mut declared = deployment.clone();
    declared["engine_config"]["memory"] = json!({"kv_cache": "6GiB"});
    for refusal in [NoModel, Draft] {
        for deployment in [&deployment, &declared] {
            let error = resolve_effective_with_checkpoint(
                deployment,
                &host,
                facts(8 * GIB, 0, GgufKv::Refused(refusal)),
            )
            .unwrap_err();
            assert_eq!(error.path, "engine_config.memory", "{error}");
            assert!(error.detail.contains(refusal.reason()), "{error}");
        }
    }
    let with = |engine_config: Value| {
        let mut deployment = deployment.clone();
        deployment["engine_config"] = engine_config;
        resolve_effective_with_checkpoint(&deployment, &host, facts(8 * GIB, 5 * GIB, dense()))
    };
    let extra = |args: Value| {
        with(json!({"context_length": 8192, "accept_extra_args": true, "extra_args": args}))
    };
    for args in [
        json!(["--spec-type", "ngram-mod,draft-mtp"]),
        json!(["--spec-type", "draft-simple"]),
        json!(["--model-draft", "/srv/drafts/d.gguf"]),
        json!(["--load-mode", "mlock"]),
        json!(["--load-mode", "mmap+mlock"]),
    ] {
        refused(&extra(args.clone()).unwrap_err());
    }
    for args in [
        json!(["--override-tensor", "exps=CPU"]),
        json!(["--cpu-moe"]),
        json!(["--n-cpu-moe", "4"]),
        json!(["--n_cpu_ffn", "4"]),
        json!(["--no-kv-offload"]),
    ] {
        let config = json!({
            "context_length": 8192, "accept_extra_args": true, "extra_args": args
        });
        let error = with(config.clone()).unwrap_err();
        assert_eq!(error.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
        assert_eq!(error.path, "engine_config.extra_args");
        let mut declared = config;
        declared["memory"] = json!({"kv_cache": "6GiB"});
        assert_eq!(memory(&with(declared).unwrap()).kv_cache_bytes, 6 * GIB);
    }
    let error =
        with(json!({"context_length": 8192, "llamacpp": {"n_gpu_layers": 20}})).unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
    assert_eq!(error.path, "engine_config.llamacpp.n_gpu_layers");
    // Weight-free speculation, the default load mode and every layer derive.
    for args in [
        json!(["--spec-type", "ngram-mod"]),
        json!(["--load-mode", "mmap"]),
        json!(["--cache-reuse", "256"]),
    ] {
        assert_eq!(memory(&extra(args).unwrap()).kv_cache_bytes, KV);
    }
    assert_eq!(
        memory(
            &with(json!({"context_length": 8192, "llamacpp": {"n_gpu_layers": "all"}})).unwrap()
        )
        .kv_cache_bytes,
        KV
    );
    // A declared KV cache sizes the request with the loaded weights,
    // the draft model's included.
    let declared = with(
        json!({"context_length": 8192, "memory": {"kv_cache": "6GiB"},
        "accept_extra_args": true, "extra_args": ["--model-draft", "/srv/drafts/d.gguf"]}),
    )
    .unwrap();
    assert_eq!(memory(&declared).kv_cache_bytes, 6 * GIB);
    assert_eq!(
        memory(&declared).request_bytes,
        5 * GIB + 6 * GIB + unified_margin(Engine::Llamacpp, Some(5 * GIB))
    );
    // A declared short form resolves unchanged, whatever the header.
    let mut short = deployment.clone();
    short["resources"] = json!({"gpu": "11GiB", "ram": "2GiB"});
    let effective = resolve_effective_with_checkpoint(
        &short,
        &host,
        facts(8 * GIB, 5 * GIB, GgufKv::Refused(SlidingWindow)),
    )
    .unwrap();
    assert_eq!(phase_bytes(&effective)[1], vec![13 * GIB]);
    assert_eq!(memory(&effective).kv_cache_bytes, 13 * GIB - 5 * GIB);
}

// T42 T26 (ADR 0029 §5, §9, SPEC §3; found by review): with `--fit off`
// llama-server allocates the whole cache its context and slots fix, so where
// the header makes that cache calculable a declared KV cache, request or
// `resources` that leaves less for it is refused naming the field; one that
// holds it resolves as declared. A draft context only adds to the cache, so
// the bound stands beside a draft model. Where Keystone cannot tell (another
// cache layout, cache layers off the GPU) the declared estimate stands.
#[test]
fn a_declared_budget_holds_the_calculable_cache() {
    let (deployment, host) = fixture();
    let margin = unified_margin(Engine::Llamacpp, Some(5 * GIB));
    let with = |engine_config: Value, resources: Option<Value>, kv: GgufKv| {
        let mut deployment = deployment.clone();
        deployment["engine_config"] = engine_config;
        if let Some(resources) = resources {
            deployment["resources"] = resources;
        }
        resolve_effective_with_checkpoint(&deployment, &host, facts(8 * GIB, 5 * GIB, kv))
    };
    let memory_only = |memory: Value| json!({"context_length": 8192, "memory": memory});
    let below = [
        (
            memory_only(json!({"kv_cache": "1GiB"})),
            None,
            "engine_config.memory.kv_cache",
        ),
        (
            memory_only(json!({"request": format!("{}B", 5 * GIB + KV + margin - 1)})),
            None,
            "engine_config.memory.request",
        ),
        (
            json!({"context_length": 8192}),
            Some(json!({"gpu": "7GiB", "ram": "1GiB"})),
            "resources",
        ),
        (
            json!({"context_length": 8192, "memory": {"kv_cache": "1GiB"},
                   "accept_extra_args": true, "extra_args": ["--model-draft", "/srv/drafts/d.gguf"]}),
            None,
            "engine_config.memory.kv_cache",
        ),
    ];
    for (engine_config, resources, path) in below {
        let error = with(engine_config, resources, dense()).unwrap_err();
        assert_eq!(error.path, path, "{error}");
        assert!(error.detail.contains(&KV.to_string()), "{error}");
    }
    let kv = memory(&with(memory_only(json!({"kv_cache": "4GiB"})), None, dense()).unwrap())
        .kv_cache_bytes;
    assert_eq!(kv, KV);
    let request = format!("{}B", 5 * GIB + KV + margin);
    let effective = with(memory_only(json!({"request": request})), None, dense()).unwrap();
    assert_eq!(memory(&effective).kv_cache_bytes, KV);
    let effective = with(
        json!({"context_length": 8192}),
        Some(json!({"gpu": "9GiB", "ram": "1GiB"})),
        dense(),
    )
    .unwrap();
    assert_eq!(memory(&effective).kv_cache_bytes, 10 * GIB - 5 * GIB);
    // Unknowable: another layout, or cache layers off the GPU.
    let small = json!({"kv_cache": "1GiB"});
    for (engine_config, kv) in [
        (
            memory_only(small.clone()),
            GgufKv::Refused(GgufKvRefusal::SlidingWindow),
        ),
        (
            json!({"context_length": 8192, "memory": small,
                   "llamacpp": {"n_gpu_layers": 20}}),
            dense(),
        ),
        (
            json!({"context_length": 8192, "memory": {"kv_cache": "1GiB"},
                   "accept_extra_args": true, "extra_args": ["--no-kv-offload"]}),
            dense(),
        ),
    ] {
        let effective = with(engine_config, None, kv).unwrap();
        assert_eq!(memory(&effective).kv_cache_bytes, GIB);
    }
}

// T42 T26 #337: placement that already prevented automatic sizing now refuses
// before measurement, even while the GGUF header is still pending.
#[test]
fn placement_without_a_budget_is_refused_before_a_pending_header() {
    let (deployment, mut host) = fixture();
    for discrete_host in [false, true] {
        if discrete_host {
            discrete(&mut host);
        }
        for config in [
            json!({"extra_args": ["--override-tensor", "exps=CPU"], "accept_extra_args": true}),
            json!({"extra_args": ["--cpu-moe"], "accept_extra_args": true}),
            json!({"extra_args": ["--n-cpu-moe", "4"], "accept_extra_args": true}),
            json!({"extra_args": ["--n-cpu-ffn", "4"], "accept_extra_args": true}),
            json!({"extra_args": ["--no-kv-offload"], "accept_extra_args": true}),
            json!({"llamacpp": {"n_gpu_layers": 0}}),
            json!({"llamacpp": {"n_gpu_layers": 20}}),
            json!({"llamacpp": {"n_gpu_layers": 999}}),
        ] {
            let mut deployment = deployment.clone();
            deployment["engine_config"] = config;
            deployment["engine_config"]["context_length"] = json!(8192);
            for facts in [CheckpointFacts::default(), CheckpointFacts::provisional()] {
                let error =
                    resolve_effective_with_checkpoint(&deployment, &host, facts).unwrap_err();
                assert_eq!(
                    error.code,
                    ConfigErrorCode::LlamacppSplitMemoryUnsupported,
                    "{error}"
                );
                assert!(
                    error
                        .detail
                        .contains("declare engine_config.memory.request"),
                    "{error}"
                );
            }
        }
    }
}

// T42 T26: only placement moves before missing facts. mlock and draft-cache
// uncertainty still permit the pending-header provisional revision.
#[test]
fn nonplacement_derivation_refusals_keep_provisional_acceptance() {
    let (deployment, host) = fixture();
    for args in [
        json!(["--load-mode", "mlock"]),
        json!(["--load-mode", "mmap+mlock"]),
        json!(["--spec-type", "draft-mtp"]),
        json!(["--model-draft", "/srv/drafts/d.gguf"]),
    ] {
        for fixed in [false, true] {
            let mut deployment = deployment.clone();
            let mut host = host.clone();
            if fixed {
                host["runtime_profiles"]["local"]["args"] = args.clone();
            } else {
                deployment["engine_config"]["accept_extra_args"] = json!(true);
                deployment["engine_config"]["extra_args"] = args.clone();
            }
            let unmeasured =
                resolve_effective_with_checkpoint(&deployment, &host, CheckpointFacts::default())
                    .unwrap_err();
            assert_eq!(unmeasured.code, ConfigErrorCode::NotMaterializable);
            let provisional = resolve_effective_with_checkpoint(
                &deployment,
                &host,
                CheckpointFacts::provisional(),
            )
            .unwrap();
            let text = serde_json::to_string(&provisional).unwrap();
            assert_eq!(decode_effective_snapshot(&text).unwrap(), provisional);
            let measured =
                resolve_effective_with_checkpoint(&deployment, &host, facts(GIB, GIB, dense()))
                    .unwrap_err();
            refused(&measured);
        }
    }
    // A non-placement profile reason must not hide deployment placement.
    let mut deployment = deployment;
    let mut host = host;
    host["runtime_profiles"]["local"]["args"] = json!(["--load-mode", "mlock"]);
    deployment["engine_config"]["accept_extra_args"] = json!(true);
    deployment["engine_config"]["extra_args"] = json!(["--cpu-moe"]);
    let error = resolve_effective_with_checkpoint(&deployment, &host, CheckpointFacts::default())
        .unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
    assert_eq!(error.path, "engine_config.extra_args");
}

// T42 T26: policy-only resize preserves an accepted pending placement without
// exempting measured derivation failures or unrelated new-revision checks.
#[test]
fn policy_resize_exception_is_limited_to_pending_llamacpp_placement() {
    let (deployment, host) = fixture();
    for placement in [
        json!({"extra_args": ["--cpu-moe"], "accept_extra_args": true}),
        json!({"llamacpp": {"n_gpu_layers": 0}}),
        json!({"llamacpp": {"n_gpu_layers": 20}}),
    ] {
        let mut deployment = deployment.clone();
        deployment["engine_config"]
            .as_object_mut()
            .unwrap()
            .extend(placement.as_object().unwrap().clone());
        let ordinary =
            resolve_effective_with_checkpoint(&deployment, &host, CheckpointFacts::provisional())
                .unwrap_err();
        assert_eq!(
            ordinary.code,
            ConfigErrorCode::LlamacppSplitMemoryUnsupported
        );
        let resize = CheckpointFacts {
            policy_resize_llamacpp_placement: true,
            ..CheckpointFacts::provisional()
        };
        let pending = resolve_effective_with_checkpoint(&deployment, &host, resize).unwrap();
        let text = serde_json::to_string(&pending).unwrap();
        assert_eq!(decode_effective_snapshot(&text).unwrap(), pending);
        let missing = resolve_effective_with_checkpoint(
            &deployment,
            &host,
            CheckpointFacts {
                policy_resize_llamacpp_placement: true,
                ..CheckpointFacts::default()
            },
        )
        .unwrap_err();
        assert_eq!(missing.code, ConfigErrorCode::NotMaterializable);
        let measured = resolve_effective_with_checkpoint(
            &deployment,
            &host,
            CheckpointFacts {
                policy_resize_llamacpp_placement: true,
                ..facts(GIB, GIB, dense())
            },
        )
        .unwrap_err();
        refused(&measured);
    }
    for args in [
        json!(["--load-mode", "mlock"]),
        json!(["--spec-type", "draft-mtp"]),
    ] {
        let mut deployment = deployment.clone();
        deployment["engine_config"]["accept_extra_args"] = json!(true);
        deployment["engine_config"]["extra_args"] = args;
        let measured = resolve_effective_with_checkpoint(
            &deployment,
            &host,
            CheckpointFacts {
                policy_resize_llamacpp_placement: true,
                ..facts(GIB, GIB, dense())
            },
        )
        .unwrap_err();
        refused(&measured);
    }
    let all: Value = serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let mut deployment = deployment;
    deployment["resources"] = all["deployment"]["resources"].clone();
    deployment["resources"]["cold"]["devices"] = json!([]);
    let resize = CheckpointFacts {
        policy_resize_llamacpp_placement: true,
        ..CheckpointFacts::provisional()
    };
    let uncovered = resolve_effective_with_checkpoint(&deployment, &host, resize).unwrap_err();
    assert_eq!(uncovered.path, "resources.devices");
    assert!(
        uncovered.detail.contains("larger neighbouring phase"),
        "{uncovered}"
    );
    // The broader accepted-revision mode would have skipped this rule.
    resolve_effective_with_checkpoint(
        &deployment,
        &host,
        CheckpointFacts {
            accepted_revision: true,
            ..CheckpointFacts::provisional()
        },
    )
    .unwrap();
}

// T42 T26: automatic topology's no-fit decision keeps its candidate-table
// explanation and selects the same placement remedy as explicit sizing.
#[test]
fn auto_topology_placement_failure_keeps_the_table_and_custom_remedy() {
    let (mut deployment, mut host) = fixture();
    discrete(&mut host);
    deployment.as_object_mut().unwrap().remove("devices");
    deployment["topology"] = json!("auto");
    deployment["engine_config"]["memory"] = json!({"kv_cache": "1GiB"});
    let known = CheckpointFacts {
        weights_bytes: Some(17 * GIB),
        ..CheckpointFacts::default()
    };
    let baseline = resolve_effective_with_checkpoint(&deployment, &host, known).unwrap_err();
    assert_eq!(baseline.code, ConfigErrorCode::UnsupportedCombination);
    assert_eq!(baseline.path, "topology");
    assert!(
        baseline.detail.contains("no tensor-parallel size"),
        "{baseline}"
    );
    for placement in [
        json!({"llamacpp": {"n_gpu_layers": 0}}),
        json!({"llamacpp": {"n_gpu_layers": 20}}),
        json!({"extra_args": ["--cpu-moe"], "accept_extra_args": true}),
    ] {
        let mut deployment = deployment.clone();
        deployment["engine_config"]
            .as_object_mut()
            .unwrap()
            .extend(placement.as_object().unwrap().clone());
        let error = resolve_effective_with_checkpoint(&deployment, &host, known).unwrap_err();
        assert_eq!(error.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
        assert_eq!(error.path, "topology");
        assert!(error.detail.starts_with(&baseline.detail), "{error}");
        assert!(
            error.detail.contains("keystone engine add --custom"),
            "{error}"
        );
        let accepted = CheckpointFacts {
            accepted_revision: true,
            ..known
        };
        assert_eq!(
            resolve_effective_with_checkpoint(&deployment, &host, accepted).unwrap_err(),
            baseline,
        );
        let pending = CheckpointFacts {
            provisional_measurement: true,
            ..accepted
        };
        assert_eq!(
            resolve_effective_with_checkpoint(&deployment, &host, pending).unwrap_err(),
            error,
        );
    }
}

// T42 T26: long-form Ready allocations, not optional device claims, decide
// whether the existing declared whole-model bound is a device bound.
#[test]
fn long_form_device_budgets_get_the_remedy_without_device_claims() {
    let (mut deployment, mut host) = fixture();
    discrete(&mut host);
    deployment.as_object_mut().unwrap().remove("devices");
    let active = json!({
        "allocations": [
            {"domain": "gpu0", "bytes": "7GiB", "host_kv_bytes": "0B"},
            {"domain": "system", "bytes": "8GiB", "host_kv_bytes": "0B"}
        ],
        "devices": [],
    });
    let parked = json!({
        "allocations": [
            {"domain": "gpu0", "bytes": "0B", "host_kv_bytes": "0B"},
            {"domain": "system", "bytes": "0B", "host_kv_bytes": "0B"}
        ],
        "devices": [],
    });
    deployment["resources"] = json!({
        "cold": active, "ready": active, "parking": active,
        "parked": parked, "wake": active,
    });
    let known = CheckpointFacts {
        weights_bytes: Some(17 * GIB),
        ..CheckpointFacts::default()
    };
    let baseline = resolve_effective_with_checkpoint(&deployment, &host, known).unwrap_err();
    assert_eq!(baseline.code, ConfigErrorCode::UnsupportedCombination);
    assert_eq!(baseline.path, "resources");
    assert!(
        baseline
            .detail
            .contains("weights fill the declared Ready allocation"),
        "{baseline}"
    );
    for placement in [
        json!({"llamacpp": {"n_gpu_layers": 0}}),
        json!({"llamacpp": {"n_gpu_layers": 20}}),
        json!({"extra_args": ["--override-tensor", "exps=CPU"], "accept_extra_args": true}),
    ] {
        let mut deployment = deployment.clone();
        deployment["engine_config"]
            .as_object_mut()
            .unwrap()
            .extend(placement.as_object().unwrap().clone());
        let error = resolve_effective_with_checkpoint(&deployment, &host, known).unwrap_err();
        assert_eq!(error.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
        assert_eq!(error.path, "resources");
        assert!(
            error.detail.contains("keystone engine add --custom"),
            "{error}"
        );
        let accepted = CheckpointFacts {
            accepted_revision: true,
            ..known
        };
        assert_eq!(
            resolve_effective_with_checkpoint(&deployment, &host, accepted).unwrap_err(),
            baseline,
        );
    }
}

// T42 T26: declared placement budgets keep the same unified/device charges,
// including CPU-only execution and declarations through memory alone.
#[test]
fn declared_placement_preserves_unified_and_device_accounting() {
    let (deployment, mut host) = fixture();
    for discrete_host in [false, true] {
        if discrete_host {
            discrete(&mut host);
        }
        for budget in [
            json!({"resources": {"gpu": "7GiB", "ram": "12GiB"}}),
            json!({"engine_config": {"memory": {"request": "12GiB"}}}),
            json!({"engine_config": {"memory": {"kv_cache": "1GiB"}}}),
        ] {
            let mut declared = deployment.clone();
            declared
                .as_object_mut()
                .unwrap()
                .extend(budget.as_object().unwrap().clone());
            declared["engine_config"]["context_length"] = json!(8192);
            // An unreadable cache layout leaves the existing declared budget
            // intact; selected GGUF weights still differ from the whole source.
            let known = facts(17 * GIB, GIB, GgufKv::Refused(GgufKvRefusal::Unreadable));
            let baseline = resolve_effective_with_checkpoint(&declared, &host, known).unwrap();
            for placement in [
                json!({"extra_args": ["--cpu-moe"], "accept_extra_args": true}),
                json!({"extra_args": ["--no-kv-offload"], "accept_extra_args": true}),
                json!({"extra_args": ["--override-tensor", "exps=CPU"], "accept_extra_args": true}),
                json!({"llamacpp": {"n_gpu_layers": 0}}),
                json!({"llamacpp": {"n_gpu_layers": 20}}),
            ] {
                let mut placed = declared.clone();
                placed["engine_config"]
                    .as_object_mut()
                    .unwrap()
                    .extend(placement.as_object().unwrap().clone());
                let effective = resolve_effective_with_checkpoint(&placed, &host, known).unwrap();
                assert_eq!(effective.resources, baseline.resources);
                assert_eq!(
                    memory(&effective).request_bytes,
                    memory(&baseline).request_bytes
                );
                if budget.get("resources").is_some() {
                    assert_eq!(
                        phase_bytes(&effective)[1],
                        if discrete_host {
                            vec![7 * GIB, 12 * GIB]
                        } else {
                            vec![19 * GIB]
                        }
                    );
                }
            }
        }
    }
}

// T42 T26 #337: on an 8-GiB card a known 17-GiB model cannot fit an
// impossible total budget or a memory-only declaration without resources.ram.
// All four existing whole-model failure sites have semantic coverage.
#[test]
fn known_device_whole_model_failures_name_the_custom_engine_remedy() {
    use keystone_config::llamacpp::check_split_memory;
    let (deployment, mut host) = fixture();
    discrete(&mut host);
    host["resource_policy"]["domains"]["gpu0"]["managed_limit"] = json!("7GiB");
    host["resource_policy"]["domains"]["gpu0"]["free_reserve"] = json!("1GiB");
    for (budget, path, failure, weights) in [
        (
            json!({"resources": {"gpu": "7GiB", "ram": "8GiB"}}),
            "resources",
            "weights fill the declared Ready allocation",
            17 * GIB,
        ),
        (
            json!({"engine_config": {"memory": {"request": "7GiB"}}}),
            "engine_config.memory.kv_cache",
            "derived_kv_cache_bytes=",
            17 * GIB,
        ),
        (
            json!({"engine_config": {"memory": {"request": "7GiB", "kv_cache": "1GiB"}}}),
            "engine_config.memory",
            "weights plus the KV cache exceed",
            17 * GIB,
        ),
        (
            json!({"engine_config": {"memory": {"kv_cache": "1GiB"}}}),
            "engine_config.memory.request",
            "insufficient_device_memory",
            17 * GIB,
        ),
    ] {
        let mut declared = deployment.clone();
        declared
            .as_object_mut()
            .unwrap()
            .extend(budget.as_object().unwrap().clone());
        declared["engine_config"]["context_length"] = json!(8192);
        // The selected model size is known, but no header or digest is needed.
        let known = CheckpointFacts {
            weights_bytes: Some(weights),
            ..CheckpointFacts::default()
        };
        let baseline = resolve_effective_with_checkpoint(&declared, &host, known).unwrap_err();
        assert_eq!(
            baseline.code,
            ConfigErrorCode::UnsupportedCombination,
            "{baseline}"
        );
        assert_eq!(baseline.path, path, "{baseline}");
        assert!(baseline.detail.contains(failure), "{baseline}");
        for placement in [
            json!({"extra_args": ["--override-tensor", "exps=CPU"], "accept_extra_args": true}),
            json!({"llamacpp": {"n_gpu_layers": 0}}),
            json!({"llamacpp": {"n_gpu_layers": 20}}),
        ] {
            let mut placed = declared.clone();
            placed["engine_config"]
                .as_object_mut()
                .unwrap()
                .extend(placement.as_object().unwrap().clone());
            check_split_memory(&placed, Engine::Llamacpp, &[]).unwrap();
            let error = resolve_effective_with_checkpoint(&placed, &host, known).unwrap_err();
            assert_eq!(
                error.code,
                ConfigErrorCode::LlamacppSplitMemoryUnsupported,
                "{error}"
            );
            assert_eq!(error.path, path, "{error}");
            assert!(error.detail.contains(failure), "{error}");
            assert!(
                error.detail.contains("keystone engine add --custom"),
                "{error}"
            );
            assert!(
                error.detail.contains("only through `resources.ram`"),
                "{error}"
            );
            assert!(
                error
                    .detail
                    .contains("Raise the GPU budget so it holds the whole model"),
                "{error}"
            );
            let accepted = CheckpointFacts {
                accepted_revision: true,
                ..known
            };
            let retained = resolve_effective_with_checkpoint(&placed, &host, accepted).unwrap_err();
            assert_eq!(retained, baseline);
            let pending = CheckpointFacts {
                provisional_measurement: true,
                ..accepted
            };
            let first_measurement =
                resolve_effective_with_checkpoint(&placed, &host, pending).unwrap_err();
            assert_eq!(first_measurement, error);
        }
    }
}

// T14 T26: a request above the card limit is not caused by CPU placement.
#[test]
fn a_declared_request_above_the_card_keeps_its_original_capacity_refusal() {
    let (mut deployment, mut host) = fixture();
    discrete(&mut host);
    host["resource_policy"]["domains"]["gpu0"]["managed_limit"] = json!("7GiB");
    host["resource_policy"]["domains"]["gpu0"]["free_reserve"] = json!("1GiB");
    deployment["engine_config"]["memory"] = json!({"request": "7GiB", "kv_cache": "1GiB"});
    let facts = CheckpointFacts {
        weights_bytes: Some(GIB),
        ..CheckpointFacts::default()
    };
    let baseline = resolve_effective_with_checkpoint(&deployment, &host, facts).unwrap_err();
    assert_eq!(baseline.code, ConfigErrorCode::UnsupportedCombination);
    assert!(baseline.detail.starts_with("insufficient_device_memory:"));
    for placement in [
        json!({"llamacpp": {"n_gpu_layers": 20}}),
        json!({"extra_args": ["--cpu-moe"], "accept_extra_args": true}),
    ] {
        let mut placed = deployment.clone();
        placed["engine_config"]
            .as_object_mut()
            .unwrap()
            .extend(placement.as_object().unwrap().clone());
        assert_eq!(
            resolve_effective_with_checkpoint(&placed, &host, facts).unwrap_err(),
            baseline
        );
    }
}

// T14 T26: values that explicitly leave placement on the GPU add no split remedy.
#[test]
fn no_cpu_placement_values_keep_the_whole_model_budget_remedy() {
    let (mut deployment, mut host) = fixture();
    discrete(&mut host);
    deployment["resources"] = json!({"gpu": "7GiB", "ram": "12GiB"});
    let facts = CheckpointFacts {
        weights_bytes: Some(17 * GIB),
        ..CheckpointFacts::default()
    };
    let baseline = resolve_effective_with_checkpoint(&deployment, &host, facts).unwrap_err();
    for placement in [
        json!({"llamacpp": {"n_gpu_layers": "all"}}),
        json!({"extra_args": ["--n-cpu-moe", "0"], "accept_extra_args": true}),
        json!({"extra_args": ["--n-cpu-ffn", "0"], "accept_extra_args": true}),
        json!({"extra_args": ["--override-tensor", "exps=CUDA0"], "accept_extra_args": true}),
    ] {
        let mut placed = deployment.clone();
        placed["engine_config"]
            .as_object_mut()
            .unwrap()
            .extend(placement.as_object().unwrap().clone());
        assert_eq!(
            resolve_effective_with_checkpoint(&placed, &host, facts).unwrap_err(),
            baseline
        );
        if let Some(args) = placement["extra_args"].as_array() {
            let args: Vec<String> = args
                .iter()
                .map(|value| value.as_str().unwrap().to_owned())
                .collect();
            let mut fixed = host.clone();
            fixed["runtime_profiles"]["local"]["args"] =
                Value::Array(args.iter().cloned().map(Value::String).collect());
            assert_eq!(
                resolve_effective_with_checkpoint(&deployment, &fixed, facts).unwrap_err(),
                baseline
            );
        }
    }
    deployment["resources"] = json!({"gpu": "7GiB", "ram": "8GiB"});
    deployment["engine_config"]["llamacpp"] = json!({"n_gpu_layers": 999});
    let uncertain = resolve_effective_with_checkpoint(&deployment, &host, facts).unwrap_err();
    assert!(uncertain.detail.contains("Raise the GPU budget"));
    assert!(uncertain.detail.contains("keystone engine add --custom"));
}

// T42 T26 #337: only the first measurement of a pending revision selects the
// new remedy. Measured revisions still decode/refresh by their accepted rules.
#[test]
fn provisional_measurement_recodes_only_existing_snapshot_sizing_failures() {
    let (deployment, mut host) = fixture();
    discrete(&mut host);
    for placement in [
        json!({"extra_args": ["--override-tensor", "exps=CPU"], "accept_extra_args": true}),
        json!({"llamacpp": {"n_gpu_layers": 0}}),
        json!({"llamacpp": {"n_gpu_layers": 20}}),
    ] {
        let mut placed = deployment.clone();
        placed["resources"] = json!({"gpu": "7GiB", "ram": "8GiB"});
        placed["engine_config"]
            .as_object_mut()
            .unwrap()
            .extend(placement.as_object().unwrap().clone());
        let pending =
            resolve_effective_with_checkpoint(&placed, &host, CheckpointFacts::provisional())
                .unwrap();
        let pending_json = serde_json::to_string(&pending).unwrap();
        assert_eq!(decode_effective_snapshot(&pending_json).unwrap(), pending);
        let known = facts(17 * GIB, 17 * GIB, dense());
        let original = resolve_snapshot_with_checkpoint(&pending_json, known).unwrap_err();
        assert_eq!(original.code, ConfigErrorCode::UnsupportedCombination);
        let first_measurement = resolve_snapshot_with_checkpoint(
            &pending_json,
            CheckpointFacts {
                provisional_measurement: true,
                ..known
            },
        )
        .unwrap_err();
        assert_eq!(
            first_measurement.code,
            ConfigErrorCode::LlamacppSplitMemoryUnsupported
        );
        assert!(first_measurement
            .detail
            .contains("keystone engine add --custom"));
        let worked =
            resolve_effective_with_checkpoint(&placed, &host, facts(GIB, GIB, dense())).unwrap();
        let worked_json = serde_json::to_string(&worked).unwrap();
        assert_eq!(decode_effective_snapshot(&worked_json).unwrap(), worked);
        let refreshed = resolve_snapshot_with_checkpoint(&worked_json, known).unwrap_err();
        assert_eq!(refreshed, original);
        // The transient marker never enables new no-budget acceptance checks.
        placed.as_object_mut().unwrap().remove("resources");
        resolve_effective_with_checkpoint(
            &placed,
            &host,
            CheckpointFacts {
                accepted_revision: true,
                provisional_measurement: true,
                ..CheckpointFacts::provisional()
            },
        )
        .unwrap();
    }
}

// T42 T26 (ADR 0029 §8, §9, ADR 0014 amendment A6; found by review): the draft
// a host-fixed or an extra `--model-draft` names is measured with every shard
// where a host measures a checkpoint (located without resolving) and where it
// launches one (resolved) alike. A host-fixed draft outside
// security.approved_paths is refused at resolution, declared budget or not,
// instead of being left out of it.
#[test]
fn a_named_draft_is_counted_whole_or_refused() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("store");
    write(
        &store.join("model/m.gguf"),
        &header(3, &llama(32, V::U32(8))),
        1000,
    );
    let drafts = root.path().join("drafts");
    write(&drafts.join("d-00001-of-00002.gguf"), b"GGUF", 70);
    write(&drafts.join("d-00002-of-00002.gguf"), b"", 700);
    write(&root.path().join("elsewhere/d.gguf"), b"GGUF", 9);
    let (mut deployment, mut host) = fixture();
    host["model_store"]["path"] = json!(store);
    host["runtime_profiles"]["local"]["security"]["approved_paths"] = json!([drafts]);
    deployment["model"]["path"] = json!(store.join("model"));
    deployment["engine_config"] = json!({"context_length": 8192, "memory": {"kv_cache": "4GiB"}});
    let first = drafts.join("d-00001-of-00002.gguf").display().to_string();
    let resolve = |deployment: &Value, host: &Value| {
        let gguf = checkpoint_location(deployment, host).unwrap().gguf_facts();
        let facts = CheckpointFacts {
            weights_bytes: Some(1000),
            gguf,
            ..CheckpointFacts::default()
        };
        (
            gguf,
            resolve_effective_with_checkpoint(deployment, host, facts),
        )
    };
    // An extra draft and a host-fixed one inside the approved paths.
    let mut extra = deployment.clone();
    extra["engine_config"]["accept_extra_args"] = json!(true);
    extra["engine_config"]["extra_args"] = json!(["--model-draft", first]);
    let mut fixed = host.clone();
    fixed["runtime_profiles"]["local"]["args"] = json!(["--model-draft", first]);
    for (deployment, host) in [(&extra, &host), (&deployment, &fixed)] {
        let (gguf, effective) = resolve(deployment, host);
        assert_eq!(gguf.unwrap().weights_bytes, 1000 + 70 + 700);
        let effective = effective.unwrap();
        assert_eq!(memory(&effective).weights_bytes, Some(1000 + 70 + 700));
        assert_eq!(effective.gguf_facts(), gguf, "the launch measures the same");
    }
    // A host-fixed draft outside the approved paths.
    let outside = root.path().join("elsewhere/d.gguf").display().to_string();
    fixed["runtime_profiles"]["local"]["args"] = json!(["--model-draft", outside]);
    let (gguf, effective) = resolve(&deployment, &fixed);
    assert_eq!(gguf.unwrap().kv, GgufKv::Refused(GgufKvRefusal::Draft));
    let error = effective.unwrap_err();
    assert_eq!(error.path, "engine_config.memory", "{error}");
    assert!(
        error.detail.contains(GgufKvRefusal::Draft.reason()),
        "{error}"
    );
}

// T42 (ADR 0029 §5, review focus 5): a model trained at 32k deployed at
// 65536 is refused at resolution, declared resources or not: llama.cpp would
// cap the slot and still allocate the larger cache.
#[test]
fn a_context_above_the_training_context_is_refused() {
    let (mut deployment, host) = fixture();
    deployment["engine_config"] = json!({"context_length": 65536, "max_concurrent_requests": 1});
    let error =
        resolve_effective_with_checkpoint(&deployment, &host, facts(8 * GIB, 5 * GIB, dense()))
            .unwrap_err();
    assert_eq!(error.path, "engine_config.context_length");
    assert!(error.detail.contains("32768"), "{error}");
    deployment["resources"] = json!({"gpu": "30GiB", "ram": "1GiB"});
    let error = resolve_effective_with_checkpoint(
        &deployment,
        &host,
        facts(
            8 * GIB,
            5 * GIB,
            GgufKv::Refused(GgufKvRefusal::SlidingWindow),
        ),
    )
    .unwrap_err();
    assert_eq!(error.path, "engine_config.context_length");
    // The training context itself is accepted.
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["engine_config"] = json!({"context_length": 32768, "max_concurrent_requests": 1});
    let effective =
        resolve_effective_with_checkpoint(&deployment, &host, facts(8 * GIB, 5 * GIB, dense()))
            .unwrap();
    assert_eq!(memory(&effective).kv_cache_bytes, KV);
}

// T42 (ADR 0029 §9): the files a host measures are the ones the deployment
// names, located without resolving it, and the arguments' refusals stand on
// their own.
#[test]
fn the_host_measures_the_files_the_deployment_names() {
    let (mut deployment, host) = fixture();
    deployment["engine_config"] = json!({"context_length": 8192,
        "llamacpp": {"gguf_file": "Q8_0/m.gguf", "mmproj_file": "mmproj.gguf"},
        "accept_extra_args": true, "extra_args": ["--model_draft", "/srv/drafts/d.gguf"]});
    let location = checkpoint_location(&deployment, &host).unwrap();
    assert_eq!(
        location.llamacpp,
        Some(LlamacppFiles {
            gguf_file: Some("Q8_0/m.gguf".into()),
            mmproj_file: Some("mmproj.gguf".into()),
            ple_file: None,
            moe_cache_bytes: None,
            draft_gguf_file: None,
            draft_dir: None,
            draft_confinement_root: None,
            draft_outside_root_allowed: false,
            draft: Some("/srv/drafts/d.gguf".into()),
            approved_paths: vec!["/srv/drafts".into()],
        })
    );
    let all: Value = serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let vllm = checkpoint_location(&all["deployment"], &all["host"]).unwrap();
    assert_eq!(vllm.llamacpp, None);
    assert_eq!(vllm.gguf_facts(), None);
    assert_eq!(derivation_refusal(LlamacppGpuLayers::All, &[]), None);
    assert!(derivation_refusal(LlamacppGpuLayers::Count(99), &[])
        .unwrap()
        .reason()
        .contains("n_gpu_layers 99"));
}

// T42 T26 #337: an explicitly declared CPU-offloaded discrete llama.cpp layout
// (e.g. a 17 GiB GGUF with resources: {gpu: 7GiB, ram: 12GiB} and CPU/tensor
// offload) is bounded by the combined GPU+RAM Ready allocation rather than
// asserting all checkpoint weights are GPU-resident, while preserving
// calculable KV bounds, impossible combined-budget refusals, non-offloaded
// GPU-only refusals, and checkpoint identity/loader facts.
#[test]
fn explicitly_budgeted_cpu_offload_discrete_layout_uses_combined_weight_budget() {
    use keystone_config::context_fit::llamacpp::weights_leave_gpu;

    let (deployment, mut host) = fixture();
    discrete(&mut host);
    host["resource_policy"]["domains"]["gpu0"]["managed_limit"] = json!("7GiB");
    host["resource_policy"]["domains"]["gpu0"]["free_reserve"] = json!("1GiB");

    // 1. 17 GiB GGUF with gpu: 7GiB, ram: 12GiB, explicit KV 1GiB, and CPU offload.
    let unknowable = facts(
        17 * GIB,
        17 * GIB,
        GgufKv::Refused(GgufKvRefusal::SlidingWindow),
    );
    for placement in [
        json!({"extra_args": ["--override-tensor", "exps=CPU"], "accept_extra_args": true}),
        json!({"extra_args": ["--cpu-moe"], "accept_extra_args": true}),
        json!({"extra_args": ["--n-cpu-moe", "4"], "accept_extra_args": true}),
        json!({"extra_args": ["--n-cpu-ffn", "4"], "accept_extra_args": true}),
        json!({"llamacpp": {"n_gpu_layers": 20}}),
        json!({"llamacpp": {"n_gpu_layers": 0}}),
    ] {
        let mut placed = deployment.clone();
        placed["resources"] = json!({"gpu": "7GiB", "ram": "12GiB"});
        placed["engine_config"]["memory"] = json!({"kv_cache": "1GiB"});
        placed["engine_config"]
            .as_object_mut()
            .unwrap()
            .extend(placement.as_object().unwrap().clone());
        let effective = resolve_effective_with_checkpoint(&placed, &host, unknowable).unwrap();
        let mem = memory(&effective);
        assert_eq!(mem.request_bytes, 7 * GIB);
        assert_eq!(mem.kv_cache_bytes, GIB);
        assert_eq!(mem.weights_bytes, Some(17 * GIB));
        assert_eq!(mem.checkpoint_weights_bytes(), Some(17 * GIB));
        assert_eq!(phase_bytes(&effective)[1], vec![7 * GIB, 12 * GIB]);
        let snapshot = serde_json::to_string(&effective).unwrap();
        assert_eq!(decode_effective_snapshot(&snapshot).unwrap(), effective);
        assert_eq!(
            resolve_snapshot_with_checkpoint(&snapshot, unknowable).unwrap(),
            effective
        );
    }

    // 2. Calculable KV bound is still enforced when KV stays on GPU.
    let mut tensor_offload = deployment.clone();
    tensor_offload["resources"] = json!({"gpu": "7GiB", "ram": "12GiB"});
    tensor_offload["engine_config"]["accept_extra_args"] = json!(true);
    tensor_offload["engine_config"]["extra_args"] = json!(["--override-tensor", "exps=CPU"]);
    // dense() requires 4 GiB KV; combined 19 GiB - 17 GiB leaves only 2 GiB.
    let err = resolve_effective_with_checkpoint(
        &tensor_offload,
        &host,
        facts(17 * GIB, 17 * GIB, dense()),
    )
    .unwrap_err();
    assert_eq!(err.path, "resources", "{err}");
    assert!(err.detail.contains(&KV.to_string()), "{err}");
    // Explicit 1 GiB KV is also refused against the 4 GiB calculable KV.
    let mut small_kv = tensor_offload.clone();
    small_kv["engine_config"]["memory"] = json!({"kv_cache": "1GiB"});
    let err =
        resolve_effective_with_checkpoint(&small_kv, &host, facts(17 * GIB, 17 * GIB, dense()))
            .unwrap_err();
    assert_eq!(err.path, "engine_config.memory.kv_cache", "{err}");
    assert!(err.detail.contains(&KV.to_string()), "{err}");
    // Raising RAM to 14 GiB gives 21 GiB - 17 GiB = 4 GiB == KV, which fits.
    let mut enough_ram = tensor_offload.clone();
    enough_ram["resources"] = json!({"gpu": "7GiB", "ram": "14GiB"});
    let effective =
        resolve_effective_with_checkpoint(&enough_ram, &host, facts(17 * GIB, 17 * GIB, dense()))
            .unwrap();
    assert_eq!(memory(&effective).request_bytes, 7 * GIB);
    assert_eq!(memory(&effective).kv_cache_bytes, KV);

    // 3. Impossible combined GPU+RAM budgets are still refused.
    let mut too_small_combined = tensor_offload.clone();
    too_small_combined["resources"] = json!({"gpu": "7GiB", "ram": "8GiB"});
    let err =
        resolve_effective_with_checkpoint(&too_small_combined, &host, unknowable).unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
    assert_eq!(err.path, "resources");

    let mut weights_plus_kv_too_large = tensor_offload.clone();
    weights_plus_kv_too_large["resources"] = json!({"gpu": "7GiB", "ram": "10GiB"});
    weights_plus_kv_too_large["engine_config"]["memory"] = json!({"kv_cache": "1GiB"});
    let err = resolve_effective_with_checkpoint(&weights_plus_kv_too_large, &host, unknowable)
        .unwrap_err();
    assert_eq!(err.code, ConfigErrorCode::LlamacppSplitMemoryUnsupported);
    assert_eq!(err.path, "engine_config.memory");

    // 4. Non-offloaded GPU-only layouts (and --no-kv-offload alone) still refuse
    //    when weights exceed the GPU allocation.
    for no_weight_offload in [
        json!({}),
        json!({"llamacpp": {"n_gpu_layers": "all"}}),
        json!({"extra_args": ["--n-cpu-moe", "0"], "accept_extra_args": true}),
        json!({"extra_args": ["--n-cpu-ffn", "0"], "accept_extra_args": true}),
        json!({"extra_args": ["--override-tensor", "exps=CUDA0"], "accept_extra_args": true}),
        json!({"extra_args": ["--no-kv-offload"], "accept_extra_args": true}),
    ] {
        let mut gpu_only = deployment.clone();
        gpu_only["resources"] = json!({"gpu": "7GiB", "ram": "12GiB"});
        gpu_only["engine_config"]["memory"] = json!({"kv_cache": "1GiB"});
        gpu_only["engine_config"]
            .as_object_mut()
            .unwrap()
            .extend(no_weight_offload.as_object().unwrap().clone());
        let err = resolve_effective_with_checkpoint(&gpu_only, &host, unknowable).unwrap_err();
        assert!(
            err.detail.contains("weights plus the KV cache exceed"),
            "{err}"
        );
    }

    // 5. context_fit::llamacpp::weights_leave_gpu classification checks.
    assert!(weights_leave_gpu(LlamacppGpuLayers::Count(0), &[]));
    assert!(weights_leave_gpu(LlamacppGpuLayers::Count(20), &[]));
    assert!(weights_leave_gpu(
        LlamacppGpuLayers::All,
        &["--cpu-moe".into()]
    ));
    assert!(weights_leave_gpu(
        LlamacppGpuLayers::All,
        &["--n-cpu-moe".into(), "4".into()]
    ));
    assert!(weights_leave_gpu(
        LlamacppGpuLayers::All,
        &["--n-cpu-ffn".into(), "4".into()]
    ));
    assert!(weights_leave_gpu(
        LlamacppGpuLayers::All,
        &["--override-tensor".into(), "exps=CPU".into()]
    ));
    assert!(!weights_leave_gpu(LlamacppGpuLayers::All, &[]));
    assert!(!weights_leave_gpu(
        LlamacppGpuLayers::All,
        &["--n-cpu-moe".into(), "0".into()]
    ));
    assert!(!weights_leave_gpu(
        LlamacppGpuLayers::All,
        &["--n-cpu-ffn".into(), "0".into()]
    ));
    assert!(!weights_leave_gpu(
        LlamacppGpuLayers::All,
        &["--override-tensor".into(), "exps=CUDA0".into()]
    ));
    assert!(!weights_leave_gpu(
        LlamacppGpuLayers::All,
        &["--no-kv-offload".into()]
    ));
}

// Issue #474: a declared `model.draft` on llama.cpp counts its GGUF weight
// bytes (single file, named `draft_gguf_file`, or split shards) in GGUF facts
// and checkpoint sizing, keeps provisional acceptance before measurement,
// refuses automatic KV derivation without an explicit budget, and reports
// `GgufKvRefusal::Draft` when the draft directory or `draft_gguf_file` cannot
// resolve cleanly.
#[test]
fn llamacpp_declared_model_draft_sizing_and_refusals() {
    let store = tempfile::tempdir().unwrap();
    let target_dir = store.path().join("target");
    let single_draft = store.path().join("draft-single");
    let multi_draft = store.path().join("draft-multi");
    let split_draft = store.path().join("draft-split");
    for dir in [&target_dir, &single_draft, &multi_draft, &split_draft] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let target_bytes = header(3, &llama(32, V::U32(8)));
    std::fs::write(target_dir.join("model.gguf"), &target_bytes).unwrap();
    std::fs::write(single_draft.join("drafter.gguf"), vec![0u8; 500]).unwrap();
    std::fs::write(multi_draft.join("d-Q4_K_M.gguf"), vec![0u8; 300]).unwrap();
    std::fs::write(multi_draft.join("d-Q8_0.gguf"), vec![0u8; 700]).unwrap();
    std::fs::write(split_draft.join("d-00001-of-00002.gguf"), vec![0u8; 400]).unwrap();
    std::fs::write(split_draft.join("d-00002-of-00002.gguf"), vec![0u8; 450]).unwrap();

    let (base_deployment, mut host) = fixture();
    host["model_store"]["path"] = json!(store.path());

    // 1. Single-file `model.draft` without `draft_gguf_file` adds draft bytes.
    let mut single = base_deployment.clone();
    single["model"]["path"] = json!("target");
    single["model"]["draft"] = json!({"type": "local", "path": "draft-single"});
    single["engine_config"] = json!({
        "context_length": 8192,
        "memory": {"kv_cache": "5GiB"},
    });
    let location = checkpoint_location(&single, &host).unwrap();
    assert!(location.drafter.is_some());
    let gguf = location.gguf_facts().unwrap();
    assert_eq!(gguf.weights_bytes, target_bytes.len() as i64 + 500);
    assert!(matches!(gguf.kv, GgufKv::Attention(_)));

    // 2. Multi-file `model.draft`: ambiguous without `draft_gguf_file`,
    // exact selected file with `draft_gguf_file`, refused on missing file.
    let mut multi = single.clone();
    multi["model"]["draft"] = json!({"type": "local", "path": "draft-multi"});
    let ambiguous = checkpoint_location(&multi, &host)
        .unwrap()
        .gguf_facts()
        .unwrap();
    assert_eq!(ambiguous.kv, GgufKv::Refused(GgufKvRefusal::Draft));
    assert_eq!(ambiguous.weights_bytes, 0);

    let mut named = multi.clone();
    named["engine_config"]["llamacpp"] = json!({"draft_gguf_file": "d-Q8_0.gguf"});
    let picked = checkpoint_location(&named, &host)
        .unwrap()
        .gguf_facts()
        .unwrap();
    assert_eq!(picked.weights_bytes, target_bytes.len() as i64 + 700);
    assert!(matches!(picked.kv, GgufKv::Attention(_)));

    let mut missing = multi.clone();
    missing["engine_config"]["llamacpp"] = json!({"draft_gguf_file": "missing.gguf"});
    let missing_facts = checkpoint_location(&missing, &host)
        .unwrap()
        .gguf_facts()
        .unwrap();
    assert_eq!(missing_facts.kv, GgufKv::Refused(GgufKvRefusal::Draft));

    // 3. Split-shard `model.draft` counts every shard.
    let mut split = single.clone();
    split["model"]["draft"] = json!({"type": "local", "path": "draft-split"});
    let split_facts = checkpoint_location(&split, &host)
        .unwrap()
        .gguf_facts()
        .unwrap();
    assert_eq!(
        split_facts.weights_bytes,
        target_bytes.len() as i64 + 400 + 450
    );

    // 4. Without an explicit memory budget, `model.draft` stays provisional
    // before measurement and refuses automatic KV derivation once measured;
    // with an explicit KV budget it resolves cleanly with draft weights counted.
    let mut auto_budget = base_deployment;
    auto_budget["model"]["path"] = json!("target");
    auto_budget["model"]["draft"] = json!({"type": "local", "path": "draft-single"});
    auto_budget["engine_config"] = json!({"context_length": 8192});
    let provisional = resolve_effective(&auto_budget, &host).unwrap_err();
    assert_eq!(provisional.code, ConfigErrorCode::NotMaterializable);

    let measured_facts = CheckpointFacts {
        weights_bytes: Some(gguf.weights_bytes),
        gguf: Some(gguf),
        ..Default::default()
    };
    let refusal =
        resolve_effective_with_checkpoint(&auto_budget, &host, measured_facts).unwrap_err();
    assert!(refusal.detail.contains("model.draft"), "{refusal}");

    let resolved = resolve_effective_with_checkpoint(&single, &host, measured_facts).unwrap();
    assert_eq!(resolved.gguf_facts(), Some(gguf));
    assert_eq!(
        resolved.engine_config.memory().weights_bytes,
        Some(gguf.weights_bytes)
    );

    // Unmeasured draft refusal rejects resolution even with an explicit budget.
    let draft_err = resolve_effective_with_checkpoint(
        &missing,
        &host,
        CheckpointFacts {
            weights_bytes: Some(0),
            gguf: Some(missing_facts),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        draft_err.detail.contains(GgufKvRefusal::Draft.reason()),
        "{draft_err}"
    );

    // 5. Nested `draft_gguf_file` depth (> 1 level), dot-prefixed entries,
    // in-store HF blob symlinks, and escaping/directory symlink rejection.
    let nested_draft = store.path().join("draft-nested");
    std::fs::create_dir_all(nested_draft.join("variants/q8")).unwrap();
    std::fs::create_dir_all(nested_draft.join(".cache")).unwrap();
    std::fs::write(nested_draft.join("variants/q8/draft.gguf"), vec![0u8; 600]).unwrap();
    // Dot-prefixed files/dirs are ignored as tool metadata.
    std::fs::write(nested_draft.join(".hidden.gguf"), vec![0u8; 999]).unwrap();
    std::fs::write(nested_draft.join(".cache/extra.gguf"), vec![0u8; 999]).unwrap();
    let mut nested = single.clone();
    nested["model"]["draft"] = json!({"type": "local", "path": "draft-nested"});
    nested["engine_config"]["llamacpp"] = json!({"draft_gguf_file": "variants/q8/draft.gguf"});
    let nested_facts = checkpoint_location(&nested, &host)
        .unwrap()
        .gguf_facts()
        .unwrap();
    assert_eq!(nested_facts.weights_bytes, target_bytes.len() as i64 + 600);

    // Explicitly naming a dot-prefixed file is rejected.
    let mut dot_named = nested.clone();
    dot_named["engine_config"]["llamacpp"] = json!({"draft_gguf_file": ".hidden.gguf"});
    assert_eq!(
        checkpoint_location(&dot_named, &host)
            .unwrap()
            .gguf_facts()
            .unwrap()
            .kv,
        GgufKv::Refused(GgufKvRefusal::Draft)
    );

    // In-store Hugging Face snapshot symlink (`snapshots/rev/d.gguf -> ../../blobs/hash`)
    // stays inside `model_store` and is counted cleanly.
    let hf_snap = store.path().join("hf-draft/snapshots/rev1");
    let hf_blobs = store.path().join("hf-draft/blobs");
    std::fs::create_dir_all(&hf_snap).unwrap();
    std::fs::create_dir_all(&hf_blobs).unwrap();
    std::fs::write(hf_blobs.join("abc123"), vec![0u8; 555]).unwrap();
    std::os::unix::fs::symlink(hf_blobs.join("abc123"), hf_snap.join("draft.gguf")).unwrap();
    let mut snap_dep = single.clone();
    snap_dep["model"]["draft"] = json!({"type": "local", "path": "hf-draft/snapshots/rev1"});
    let snap_facts = checkpoint_location(&snap_dep, &host)
        .unwrap()
        .gguf_facts()
        .unwrap();
    assert_eq!(snap_facts.weights_bytes, target_bytes.len() as i64 + 555);

    // Escaping symlink outside `model_store` is refused fail-closed.
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.gguf"), vec![0u8; 400]).unwrap();
    let escaping = store.path().join("draft-escaping");
    std::fs::create_dir_all(&escaping).unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret.gguf"), escaping.join("d.gguf"))
        .unwrap();
    let mut esc_dep = single.clone();
    esc_dep["model"]["draft"] = json!({"type": "local", "path": "draft-escaping"});
    assert_eq!(
        checkpoint_location(&esc_dep, &host)
            .unwrap()
            .gguf_facts()
            .unwrap()
            .kv,
        GgufKv::Refused(GgufKvRefusal::Draft)
    );

    // Local Hugging Face cache snapshot *outside* `model_store` with 1-hop
    // repository blob and 2-hop shared hub blob symlinks matches
    // CheckpointVerifier's own_root confinement and counts every shard cleanly.
    use std::os::unix::fs::PermissionsExt;
    let cache = tempfile::tempdir().unwrap();
    let hub = cache.path().join("hub");
    std::fs::create_dir(&hub).unwrap();
    std::fs::set_permissions(&hub, std::fs::Permissions::from_mode(0o700)).unwrap();
    let repo = hub.join("models--org--draft-gguf");
    let repo_blobs = repo.join("blobs");
    let snap = repo.join("snapshots/abc123");
    let shared_blobs = hub.join("blobs/aa");
    std::fs::create_dir_all(&repo_blobs).unwrap();
    std::fs::create_dir_all(&snap).unwrap();
    std::fs::create_dir_all(&shared_blobs).unwrap();
    std::fs::write(repo_blobs.join("blob1"), vec![0u8; 310]).unwrap();
    std::fs::write(shared_blobs.join("blob2"), vec![0u8; 420]).unwrap();
    std::os::unix::fs::symlink("../../blobs/aa/blob2", repo_blobs.join("blob2")).unwrap();
    std::os::unix::fs::symlink("../../blobs/blob1", snap.join("d-00001-of-00002.gguf")).unwrap();
    std::os::unix::fs::symlink("../../blobs/blob2", snap.join("d-00002-of-00002.gguf")).unwrap();
    let mut outside_hf = single.clone();
    outside_hf["model"]["draft"] = json!({"type": "local", "path": snap});
    let outside_hf_facts = checkpoint_location(&outside_hf, &host)
        .unwrap()
        .gguf_facts()
        .unwrap();
    assert_eq!(
        outside_hf_facts.weights_bytes,
        target_bytes.len() as i64 + 310 + 420
    );

    // An intermediate symlink hop that leaves the confinement boundary is
    // refused even when the second hop points back inside the store.
    let bounce_dir = tempfile::tempdir().unwrap();
    let inside_target = store.path().join("draft-bounce/real.gguf");
    let bounce_draft = store.path().join("draft-bounce");
    std::fs::create_dir_all(&bounce_draft).unwrap();
    std::fs::write(&inside_target, vec![0u8; 200]).unwrap();
    std::os::unix::fs::symlink(&inside_target, bounce_dir.path().join("bounce.gguf")).unwrap();
    std::os::unix::fs::symlink(
        bounce_dir.path().join("bounce.gguf"),
        bounce_draft.join("d.gguf"),
    )
    .unwrap();
    let mut bounce_dep = single.clone();
    bounce_dep["model"]["draft"] = json!({"type": "local", "path": "draft-bounce"});
    assert_eq!(
        checkpoint_location(&bounce_dep, &host)
            .unwrap()
            .gguf_facts()
            .unwrap()
            .kv,
        GgufKv::Refused(GgufKvRefusal::Draft)
    );

    // Split shard matching is case-sensitive on lowercase `.gguf` (matching
    // llama.cpp's `llama_split_path`), so an uppercase `.GGUF` second shard
    // does not satisfy shard 2 of a lowercase split.
    let case_split = store.path().join("draft-case-split");
    std::fs::create_dir_all(&case_split).unwrap();
    std::fs::write(case_split.join("d-00001-of-00002.gguf"), vec![0u8; 100]).unwrap();
    std::fs::write(case_split.join("d-00002-of-00002.GGUF"), vec![0u8; 100]).unwrap();
    let mut case_dep = single.clone();
    case_dep["model"]["draft"] = json!({"type": "local", "path": "draft-case-split"});
    case_dep["engine_config"]["llamacpp"] = json!({"draft_gguf_file": "d-00001-of-00002.gguf"});
    assert_eq!(
        checkpoint_location(&case_dep, &host)
            .unwrap()
            .gguf_facts()
            .unwrap()
            .kv,
        GgufKv::Refused(GgufKvRefusal::Draft)
    );
}

fn synthetic_gguf_with_tensors(tensors: &[(&str, &[u64], u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"GGUF");
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&(tensors.len() as u64).to_le_bytes());
    out.extend_from_slice(&1u64.to_le_bytes()); // 1 KV: general.architecture = "deepseek2"
    let key = b"general.architecture";
    out.extend_from_slice(&(key.len() as u64).to_le_bytes());
    out.extend_from_slice(key);
    out.extend_from_slice(&8u32.to_le_bytes()); // TYPE_STRING
    let val = b"deepseek2";
    out.extend_from_slice(&(val.len() as u64).to_le_bytes());
    out.extend_from_slice(val);
    let mut offset = 0u64;
    for (name, dims, ggml_type) in tensors {
        let nb = name.as_bytes();
        out.extend_from_slice(&(nb.len() as u64).to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(&(dims.len() as u32).to_le_bytes());
        for &d in *dims {
            out.extend_from_slice(&d.to_le_bytes());
        }
        out.extend_from_slice(&ggml_type.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += 64;
    }
    out
}

#[test]
fn llamacpp_ple_file_lazy_tables_and_moe_cache_sizing() {
    let store = tempfile::tempdir().unwrap();
    let ckpt = store.path().join("dsv41-1214");
    std::fs::create_dir_all(&ckpt).unwrap();

    // Split set 1 and 3 of 3 (shard 2 intentionally omitted because `ple_file` replaces it).
    // Shard 1 has a routed MoE expert tensor (`IQ1_S`, type 19: 256 elems -> 50 bytes)
    // of 256 * 1024 * 1024 = 268,435,456 elems -> 50 MiB, plus a dense tensor.
    let shard1 = synthetic_gguf_with_tensors(&[
        ("blk.0.attn_q.weight", &[32, 1024], 8), // Q8_0: 34 KiB
        ("blk.1.ffn_gate_exps.weight", &[256, 1024, 1024], 19), // IQ1_S: 50 MiB
    ]);
    let shard3 = synthetic_gguf_with_tensors(&[
        ("blk.2.ffn_down_exps.weight", &[256, 1024, 1024], 29), // IQ1_M: 56 MiB
    ]);
    // Standalone PLE / Engram shard: `per_layer_token_embd.weight` in `IQ4_NL` (type 20: 32 -> 18 B)
    // 32 * 4096 * 1024 = 134,217,728 elems -> 72 MiB.
    let ple_shard =
        synthetic_gguf_with_tensors(&[("per_layer_token_embd.weight", &[32, 4096, 1024], 20)]);

    // Pad files so on-disk file sizes are >= declared tensor sizes (matching real GGUF files).
    let write_padded = |name: &str, hdr: &[u8], total_len: u64| {
        let p = ckpt.join(name);
        std::fs::write(&p, hdr).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len(total_len)
            .unwrap();
    };
    const MIB: u64 = 1024 * 1024;
    write_padded("model-00001-of-00003.gguf", &shard1, 60 * MIB);
    write_padded("model-00003-of-00003.gguf", &shard3, 60 * MIB);
    write_padded("engram-IQ4_NL.gguf", &ple_shard, 72 * MIB);

    // 1. Direct tensor-summary verification.
    let s1 =
        keystone_config::gguf::read_tensor_summary_file(&ckpt.join("model-00001-of-00003.gguf"))
            .unwrap();
    assert_eq!(s1.moe_expert_bytes, 50 * MIB as i64);
    assert_eq!(s1.lazy_table_bytes, 0);
    let sp =
        keystone_config::gguf::read_tensor_summary_file(&ckpt.join("engram-IQ4_NL.gguf")).unwrap();
    assert_eq!(sp.lazy_table_bytes, 72 * MIB as i64);
    assert_eq!(sp.lazy_table_count, 1);

    // 2. Without `ple_file`, the incomplete split (shard 2 missing) is still refused.
    assert!(keystone_config::checkpoint_layout::pick_gguf(
        &ckpt,
        Some("model-00001-of-00003.gguf")
    )
    .is_err());

    // 3. With `ple_file`, `pick_gguf_with_ple` succeeds and `checkpoint_location` measures
    //    both `gguf_facts` (192 MiB total loaded) and `header_facts` (72 MiB lazy table).
    let (mut dep, mut host) = fixture();
    host["model_store"]["path"] = json!(store.path());
    dep["model"]["path"] = json!("dsv41-1214");
    dep["engine_config"] = json!({
        "context_length": 32768,
        "llamacpp": {
            "gguf_file": "model-00001-of-00003.gguf",
            "ple_file": "engram-IQ4_NL.gguf",
        },
        "accept_extra_args": true,
        "extra_args": ["--lazy-mode", "on"],
    });
    let loc = checkpoint_location(&dep, &host).unwrap();
    let gguf = loc.gguf_facts().unwrap();
    assert_eq!(gguf.weights_bytes, (192 * MIB) as i64);
    let (_layout, tables) = loc.header_facts();
    let tables = tables.expect("lazy PLE table measured from GGUF headers");
    assert_eq!(tables.bytes, (72 * MIB) as i64);
    assert_eq!(tables.count, 1);

    // 4. With `--cpu-moe --moe-cache-mib 40 --no-host --load-mode mmap`, the 106 MiB of routed
    //    MoE experts (50 + 56 MiB) is bounded to 40 MiB, reducing `gguf.weights_bytes` by 66 MiB
    //    (192 - 66 = 126 MiB).
    let mut cached_dep = dep.clone();
    cached_dep["engine_config"]["extra_args"] = json!([
        "--lazy-mode",
        "on",
        "--cpu-moe",
        "--moe-cache-mib",
        "40",
        "--no-host",
        "--load-mode",
        "mmap",
    ]);
    let cached_loc = checkpoint_location(&cached_dep, &host).unwrap();
    let cached_gguf = cached_loc.gguf_facts().unwrap();
    assert_eq!(cached_gguf.weights_bytes, (126 * MIB) as i64);

    // 5. End-to-end effective admission: a 213 GiB checkpoint (110 GiB backbone + 103 GiB lazy
    //    PLE table) fits a 121.7 GiB unified host (resources: 112 GiB) with `--lazy-mode on`,
    //    and is refused without `--lazy-mode on`.
    let mut big_host = host.clone();
    big_host["resource_policy"]["domains"]["unified"]["managed_limit"] = json!("116GiB");
    let big_facts = CheckpointFacts {
        weights_bytes: Some(213 * GIB),
        disk_tables: Some(keystone_domain::disk_tables::CheckpointTables {
            bytes: 103 * GIB,
            count: 1,
            sharded_bytes: 0,
            resident_largest_layer_bytes: 0,
        }),
        gguf: Some(GgufFacts {
            weights_bytes: 213 * GIB,
            training_context: Some(1_048_576),
            kv: GgufKv::Refused(GgufKvRefusal::Mla),
        }),
        ..CheckpointFacts::default()
    };
    let base_res = serde_json::from_str::<Value>(include_str!("fixtures/f2-deployment.json"))
        .unwrap()["deployment"]["resources"]
        .clone();
    let unified_resources = |bytes: &str| {
        let mut r = base_res.clone();
        for phase in ["cold", "ready", "parking", "wake"] {
            r[phase]["allocations"][0]["bytes"] = json!(bytes);
        }
        r
    };
    let mut big_dep = dep.clone();
    big_dep["resources"] = unified_resources("112GiB");
    let resolved = resolve_effective_with_checkpoint(&big_dep, &big_host, big_facts)
        .expect("lazy-mode on should subtract 103 GiB PLE table and admit in 112 GiB");
    let LaunchSettings::Llamacpp(settings) = &resolved.engine_config else {
        panic!("expected llamacpp");
    };
    // 213 - 103 + 1 GiB cache = 111 GiB resident (< 112 GiB Ready budget).
    assert_eq!(settings.memory.weights_bytes, Some(111 * GIB));
    assert_eq!(settings.memory.checkpoint_weights_bytes(), Some(213 * GIB));

    // Without `--lazy-mode on`, 213 GiB exceeds the 112 GiB budget and is refused.
    let mut eager_dep = big_dep.clone();
    eager_dep["engine_config"]["extra_args"] = json!([]);
    assert!(resolve_effective_with_checkpoint(&eager_dep, &big_host, big_facts).is_err());

    // 6. Snapshot round-trip preserves both `ple_file` and `disk_tables` + `gguf` sizing.
    let snapshot = serde_json::to_string(&resolved).unwrap();
    let re_resolved = keystone_config::effective::decode_effective_snapshot(&snapshot).unwrap();
    assert_eq!(re_resolved.engine_config, resolved.engine_config);

    // 7. 64 GiB fit mode (`--cpu-moe --moe-cache-mib 44000 --no-host --load-mode mmap --lazy-mode on`):
    //    when measured `gguf.weights_bytes` reflects the bounded MoE cache (8 GiB non-expert +
    //    43 GiB MoE cache + 103 GiB lazy PLE = 154 GiB), `--lazy-mode on` subtracts the 103 GiB
    //    PLE table + adds 1 GiB cache -> 52 GiB resident, admitted cleanly inside a 58 GiB budget.
    let mut fit64_dep = big_dep.clone();
    fit64_dep["resources"] = unified_resources("58GiB");
    fit64_dep["engine_config"]["extra_args"] = json!([
        "--lazy-mode",
        "on",
        "--cpu-moe",
        "--moe-cache-mib",
        "44000",
        "--no-host",
        "--load-mode",
        "mmap",
    ]);
    let fit64_facts = CheckpointFacts {
        weights_bytes: Some(213 * GIB),
        disk_tables: Some(keystone_domain::disk_tables::CheckpointTables {
            bytes: 103 * GIB,
            count: 1,
            sharded_bytes: 0,
            resident_largest_layer_bytes: 0,
        }),
        gguf: Some(GgufFacts {
            weights_bytes: 154 * GIB,
            training_context: Some(1_048_576),
            kv: GgufKv::Refused(GgufKvRefusal::Mla),
        }),
        ..CheckpointFacts::default()
    };
    let resolved_64 = resolve_effective_with_checkpoint(&fit64_dep, &big_host, fit64_facts)
        .expect("64 GiB MoE-cache + lazy-mode profile should admit in 58 GiB");
    let LaunchSettings::Llamacpp(s64) = &resolved_64.engine_config else {
        panic!("expected llamacpp");
    };
    assert_eq!(s64.memory.weights_bytes, Some(52 * GIB));
    assert_eq!(s64.memory.checkpoint_weights_bytes(), Some(213 * GIB));
}
