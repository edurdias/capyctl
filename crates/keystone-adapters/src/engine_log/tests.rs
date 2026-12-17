use super::*;

const ENGINE_KEY: &str = "0f3c9a5e7b1d2c4f6a8e0b2d4f6a8c0e1f3a5b7c9d0e2f4a6b8c0d1e3f5a7b9c";
const ADMIN_KEY: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

fn redactor() -> LogRedactor {
    let mut redactor = LogRedactor::new();
    redactor.own(ENGINE_KEY);
    redactor.own(ADMIN_KEY);
    redactor
}

// T21 / SPEC §13.3: a launch secret is redacted by value, whatever its shape,
// and the text around it survives.
#[test]
fn an_owned_secret_is_redacted_by_value_in_any_shape() {
    let mut redactor = LogRedactor::new();
    redactor.own("short-observer-cred");
    let line = "observer joined with short-observer-cred at port 9";
    let out = redactor.redact(line);
    assert!(!out.contains("short-observer-cred"), "{out}");
    assert_eq!(out, "observer joined with <redacted> at port 9");
}

// T21: the engine echoes its arguments, keys included, at its default level.
#[test]
fn an_argument_echo_carries_no_key() {
    let line = format!(
        "server_args={{'api_key': '{ENGINE_KEY}', 'admin_api_key': '{ADMIN_KEY}', 'model_path': '/m'}}"
    );
    let out = redactor().redact(&line);
    assert!(
        !out.contains(ENGINE_KEY) && !out.contains(ADMIN_KEY),
        "{out}"
    );
    assert!(out.contains("'model_path': '/m'"), "{out}");
}

// T21: every owned secret form named by SPEC §13.3 leaves no trace.
#[test]
fn every_secret_form_is_redacted() {
    let forms = [
        // A model source's token, by shape and by name.
        (
            "hf_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
            "token hf_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789 accepted",
        ),
        ("s3cr3t-pass", "HF_TOKEN=s3cr3t-pass"),
        (
            "p4ssw0rd",
            "fetch https://operator:p4ssw0rd@models.example/org/model failed",
        ),
        (
            "deadbeefsig",
            "GET https://bucket.example/w.safetensors?X-Amz-Signature=deadbeefsig&X-Amz-Expires=60",
        ),
        ("tok3n-value-1", "Authorization: Bearer tok3n-value-1"),
        ("dXNlcjpwYXNz", "authorization: Basic dXNlcjpwYXNz"),
        ("swordfish99", "\"password\": \"swordfish99\""),
        ("abcdefgh12345", "SGLANG_API_KEY=abcdefgh12345 set"),
        (
            "cGFzc3dvcmQtc2hhcGVkLWNyZWRlbnRpYWwtdGhhdC1pcy1sb25n",
            "observation cGFzc3dvcmQtc2hhcGVkLWNyZWRlbnRpYWwtdGhhdC1pcy1sb25n",
        ),
    ];
    let redactor = LogRedactor::new();
    for (secret, line) in forms {
        let out = redactor.redact(line);
        assert!(!out.contains(secret), "{line} -> {out}");
        assert!(out.contains(REDACTED), "{line} -> {out}");
    }
}

// Ordinary engine output stays legible: names, paths, revisions, None values.
#[test]
fn ordinary_output_is_kept() {
    let redactor = redactor();
    for line in [
        "INFO: 127.0.0.1:5000 - \"POST /v1/chat/completions HTTP/1.1\" 200",
        "Loading weights from /var/lib/keystone/models/org/model/snapshots/0123456789abcdef0123456789abcdef01234567",
        "api_key=None ssl_keyfile=None",
        "eos_token='</s>' max_tokens=128",
        "Missing key: model.layers.0.weight",
    ] {
        assert_eq!(redactor.redact(line), line);
    }
}

// T37 (found live 2026-10-14): SGLang's `server_args` line keeps its model
// paths. A `.` in a path (`.cache`, `keystone-0.1.3`) used to end the path,
// and the long run after it was blanked as a credential; the keys on the same
// line, a credential-length segment inside a path and URL credentials are
// still redacted.
#[test]
fn model_paths_in_the_argument_echo_are_kept() {
    let store = "/home/shardiolabs/keystone-0.1.3-live-runs/2026-10-14-1854-b18/state/models/sources/hf/nvidia/Qwen3.8-27B-NVFP4@482ca0f3b9a1c2d3e4f5a6b7c8d9e0f1a2b3c4d5";
    let hub = "/home/edurdias/.cache/huggingface/hub/models--RadixArk--Qwen3.6-35B-A3B-NVFP4/snapshots/0123456789abcdef0123456789abcdef01234567";
    let line = format!(
        "server_args=ServerArgs(model_path='{store}', tokenizer_path='{hub}', api_key='{ENGINE_KEY}', admin_api_key='{ADMIN_KEY}')"
    );
    let out = redactor().redact(&line);
    assert!(out.contains(&format!("model_path='{store}'")), "{out}");
    assert!(out.contains(&format!("tokenizer_path='{hub}'")), "{out}");
    assert!(
        !out.contains(ENGINE_KEY) && !out.contains(ADMIN_KEY),
        "{out}"
    );
    let unowned = LogRedactor::new();
    let secret = "9f8e7d6c5b4a39281706f5e4d3c2b1a09f8e7d6c5b4a39281706f5e4d3c2b1a0";
    for line in [
        format!("GET /v1/models/x.{secret} 401"),
        format!("/home/u/.cache/{secret}/w.bin"),
        "fetch https://operator:p4ssw0rd@models.example/org/Qwen3.8-27B@main failed".to_owned(),
    ] {
        let out = unowned.redact(&line);
        assert!(
            !out.contains(secret) && !out.contains("p4ssw0rd") && out.contains(REDACTED),
            "{line} -> {out}"
        );
    }
}

// The writer process receives the owned values encoded; nothing is lost.
#[test]
fn owned_values_survive_encoding() {
    let mut original = LogRedactor::new();
    original.own(ENGINE_KEY);
    original.own("short-observer-cred");
    original.own("tiny");
    let decoded = LogRedactor::decode(&original.encode());
    let line = format!("{ENGINE_KEY} short-observer-cred tiny");
    assert_eq!(decoded.redact(&line), "<redacted> <redacted> tiny");
}

#[test]
fn secret_named_variables_are_owned() {
    let env = BTreeMap::from([
        ("VLLM_API_KEY".to_owned(), "engine-key-value".to_owned()),
        (
            "KEYSTONE_VLLM_ADMIN_KEY".to_owned(),
            "admin-key-value".to_owned(),
        ),
        (
            "KEYSTONE_ENGINE_LOG".to_owned(),
            "/var/log/engine.log".to_owned(),
        ),
    ]);
    let mut redactor = LogRedactor::new();
    redactor.own_environment(&env);
    let out = redactor.redact("engine-key-value admin-key-value /var/log/engine.log");
    assert_eq!(out, "<redacted> <redacted> /var/log/engine.log");
}

fn write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
}

// T21: the tail is bounded, starts at a whole line and is redacted again.
#[test]
fn a_tail_is_bounded_and_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("launch.log");
    let mut text = String::new();
    for n in 0..4000 {
        text.push_str(&format!("line {n} of ordinary output\n"));
    }
    text.push_str(&format!(
        "echo {ENGINE_KEY}\nfetch https://u:p@h.example/x?sig=1\n"
    ));
    write(&log, &text);
    let tail = read_tail(&log, 1024).unwrap();
    assert!(tail.truncated);
    assert!(tail.text.len() <= 1024, "{}", tail.text.len());
    assert!(tail.text.starts_with("line "), "{}", tail.text);
    assert!(!tail.text.contains(ENGINE_KEY));
    assert!(!tail.text.contains("u:p@") && !tail.text.contains("sig=1"));
    assert!(tail
        .text
        .ends_with("fetch https://<redacted>@h.example/x?<redacted>\n"));
    // A request beyond the bound is clamped to it.
    let tail = read_tail(&log, usize::MAX).unwrap();
    assert!(tail.text.len() <= TAIL_MAX_BYTES);
}

#[test]
fn a_short_tail_continues_into_the_rotated_file() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("launch.log");
    write(&rotated(&log, 1), "older one\nolder two\n");
    write(&log, "newer\n");
    let tail = read_tail(&log, TAIL_DEFAULT_BYTES).unwrap();
    assert_eq!(tail.text, "older one\nolder two\nnewer\n");
    assert!(!tail.truncated);
}

// SPEC §13.3: raw development logs are never served; an absent log is named.
#[test]
fn a_raw_or_missing_log_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("launch.log");
    assert_eq!(read_tail(&log, 1024), Err(TailError::Missing));
    write(&log, "full debug output\n");
    write(&raw_marker(&log), "");
    assert_eq!(read_tail(&log, 1024), Err(TailError::Raw));
}

// T21: a tail never exceeds its bound, even where redaction lengthened the
// lines; what remains is whole lines, and the cut is reported.
#[test]
fn a_redaction_never_lengthens_the_tail_past_its_bound() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("launch.log");
    write(&log, &"api_key=a\n".repeat(64));
    let tail = read_tail(&log, 256).unwrap();
    assert!(tail.text.len() <= 256, "{}", tail.text.len());
    assert!(tail.truncated);
    assert!(
        tail.text.lines().all(|line| line == "api_key=<redacted>"),
        "{}",
        tail.text
    );
    write(&log, "short\n");
    let whole = read_tail(&log, 256).unwrap();
    assert_eq!((whole.text.as_str(), whole.truncated), ("short\n", false));
}

// T21 (owner decision 2026-10-20): the in-memory buffer of `engine_logs:
// memory` is bounded, drops the oldest whole lines first and says so.
#[test]
fn the_memory_buffer_is_bounded_to_whole_lines() {
    let mut ring = memory::Ring::with_capacity(32);
    ring.push(b"first line\n");
    ring.push(b"second line\n");
    assert_eq!(
        ring.tail(1024),
        (b"first line\nsecond line\n".to_vec(), false)
    );
    assert_eq!(ring.tail(12), (b"second line\n".to_vec(), true));
    ring.push(b"third line\n");
    // 34 bytes do not fit 32: the first line leaves whole.
    assert_eq!(
        ring.tail(1024),
        (b"second line\nthird line\n".to_vec(), true)
    );
    assert_eq!(memory::MEMORY_BYTES, 4 * 1024 * 1024);
}

// T21 (owner decision 2026-10-20): with no file and no writer answering,
// a log is missing, as before.
#[test]
fn a_log_with_neither_file_nor_buffer_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        tail_bytes(&dir.path().join("none.log"), 1024),
        Err(TailError::Missing)
    );
}

// Legacy retained windows cut both sides of their internal marker. Fragments
// there may no longer look like credentials to the ordinary shape rules.
#[test]
fn retained_window_never_exports_lines_touching_its_marker() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("legacy.log");
    write(
        &log,
        &format!(
            "safe head\ncredential-prefix-fragment{LOG_TRUNCATION_MARKER}credential-suffix-fragment\nsafe tail\n"
        ),
    );
    for tail in [
        read_tail(&log, TAIL_DEFAULT_BYTES).unwrap(),
        read_tail_file(std::fs::File::open(&log).unwrap(), TAIL_DEFAULT_BYTES).unwrap(),
    ] {
        assert!(tail.truncated);
        assert!(tail.text.contains("safe head\n"));
        assert!(tail.text.ends_with("safe tail\n"));
        assert!(!tail.text.contains("credential-prefix-fragment"));
        assert!(!tail.text.contains("credential-suffix-fragment"));
    }
}

#[test]
fn retained_window_marker_crossing_any_read_boundary_hides_its_suffix_fragment() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("legacy.log");
    let suffix = "credential-suffix-fragment\nsafe tail\n";
    write(
        &log,
        &format!("safe head\ncredential-prefix-fragment{LOG_TRUNCATION_MARKER}{suffix}"),
    );
    for cut in 0..=LOG_TRUNCATION_MARKER.len() {
        let limit = LOG_TRUNCATION_MARKER.len() - cut + suffix.len();
        for tail in [
            read_tail(&log, limit).unwrap(),
            read_tail_file(std::fs::File::open(&log).unwrap(), limit).unwrap(),
        ] {
            assert!(tail.truncated);
            assert!(tail.text.ends_with("safe tail\n"), "cut {cut}: {tail:?}");
            assert!(
                !tail.text.contains("credential-prefix-fragment"),
                "cut {cut}"
            );
            assert!(
                !tail.text.contains("credential-suffix-fragment"),
                "cut {cut}"
            );
            assert!(tail.text.len() <= limit);
        }
    }
}

#[test]
fn marker_lookbehind_preserves_complete_ordinary_engine_log_lines() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("engine.log");
    write(
        &log,
        "not-a-marker-retained]\nfirst complete\nlast complete\n",
    );
    let limit = "]\nfirst complete\nlast complete\n".len();
    for tail in [
        read_tail(&log, limit).unwrap(),
        read_tail_file(std::fs::File::open(&log).unwrap(), limit).unwrap(),
    ] {
        assert!(tail.truncated);
        assert_eq!(tail.text, "first complete\nlast complete\n");
    }
}
