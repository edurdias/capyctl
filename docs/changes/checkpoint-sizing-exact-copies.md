# Status: Checkpoint sizing exact-copy safetensors exclusion — 2026-12-05 (branch `fix/checkpoint-sizing-exact-copies`)

Implements the exact-copy checkpoint weight sizing rule for issue #332 (owner
review decision on #332):

- **Safetensors copy proof** (`capyctl-agent::checkpoint`; owner decision
  2026-12-07 adds dtype and shape): parses `model.safetensors.index.json`
  `weight_map` keys and values, and reads the bounded JSON header of each
  shard the index names. A non-indexed `.safetensors` file is left out of
  loader `weights_bytes` only when its own header (ignoring `__metadata__`)
  holds at least one tensor and every tensor in it is named by the index with
  the same dtype and shape in the indexed shard's header. Payload bytes are
  not compared. Unprovable files stay counted: `mtp.safetensors`, whose
  tensors are not in `weight_map`; non-safetensors files like
  `metal/model.bin`; a file whose tensor differs in dtype or shape; any file
  when the indexed shard's header cannot be read; and corrupted, truncated,
  oversized, or empty-tensor safetensors headers.
- **Safeguards** (`capyctl-config::engine_policy`, `capyctl-agent`,
  `capyctl-controller`): only vLLM and SGLang use this rule. Even for them,
  narrowing is disabled whenever any
  `consolidated*.safetensors` file is present in the checkpoint, whenever a
  declared draft model is present, or whenever any option in the closed
  `WEIGHT_AFFECTING_OPTIONS` list (matched via `engine_policy::parse_options`
  and `matches_name`, failing closed on unparseable arguments) is present in
  profile or deployment `extra_args`. Canonical checkpoint digests and total
  disk accounting (`total_bytes`, `entries`) always cover the full checkpoint.
- **Status visibility** (`capyctl-protocol`, `capyctl-store`, `capyctl-cli`):
  proven excluded files (count, total bytes, and bounded file list) are carried
  in `CheckpointDigestEvidence.excluded_weight_files_json`, stored on
  `checkpoint_digests`, exposed as `checkpoint_digest.excluded_weight_files` in
  status JSON, and rendered in `capyctl status deployment` text output.
- **Upgrade compatibility and shared gate rule** (`capyctl-config`,
  `capyctl-protocol`, `capyctl-agent`, `capyctl-controller`, `capyctl-store`):
  sizing, measurement, and launch gates share the same narrowing decision on
  `CheckpointLocation` and `EffectiveDeployment`. `CheckpointDigestEvidence`
  carries the verified `excluded_weight_bytes` count independently of the
  4096-byte cap on `excluded_weight_files_json`. Revisions recorded before
  narrowing existed (holding the un-narrowed total) continue to match on
  re-measurement and at both remote and embedded launch gates.
- **Verification**: unit and integration tests cover proven copies,
  `mtp.safetensors`, non-safetensors files, `consolidated*.safetensors`,
  weight-affecting options, malformed/empty headers, digest/total-byte
  invariance, status persistence, and pre-narrowing re-measurement/launch even
  when `excluded_weight_files_json` overflows 4096 bytes. CPU and Fake-engine
  tests are not live qualification; live qualification with a multi-copy
  checkpoint on a GPU host remains pending.

# Release note: Memory

- **Checkpoint sizing for vLLM and SGLang.** Non-indexed
  `.safetensors` files proven to contain only tensors already listed in
  `model.safetensors.index.json` are excluded from loader weight sizing (unless
  a `consolidated*.safetensors` file, draft model, or weight-affecting engine
  option is present), while full checkpoint digests and disk accounting remain
  unchanged. Excluded files are shown in deployment status.
