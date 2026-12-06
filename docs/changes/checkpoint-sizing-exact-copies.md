# Status: Checkpoint sizing exact-copy safetensors exclusion — 2026-12-05 (branch `fix/checkpoint-sizing-exact-copies`)

Implements the exact-copy checkpoint weight sizing rule for issue #332 (owner
review decision on #332):

- **Safetensors copy proof** (`capyctl-agent::checkpoint`): parses
  `model.safetensors.index.json` `weight_map` keys and values; for any
  non-indexed `.safetensors` file, reads its bounded safetensors JSON header
  (ignoring `__metadata__`) and excludes its bytes from loader `weights_bytes`
  only when it contains at least one tensor and every tensor name is a key in
  the root index's `weight_map`. Unprovable files (such as `mtp.safetensors`
  whose tensors are not in `weight_map`, non-safetensors files like
  `metal/model.bin`, and corrupted, truncated, oversized, or empty-tensor
  safetensors headers) fail closed and remain counted.
- **Safeguards** (`capyctl-config::engine_policy`, `capyctl-agent`,
  `capyctl-controller`): narrowing is disabled completely whenever any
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
- **Verification**: unit and integration tests cover proven copies,
  `mtp.safetensors`, non-safetensors files, `consolidated*.safetensors`,
  weight-affecting options, malformed/empty headers, digest/total-byte
  invariance, and status persistence. CPU and Fake-engine tests are not live
  qualification; live qualification with a multi-copy checkpoint on a GPU host
  remains pending.

# Release note: Memory

- **Exact-copy safetensors exclusion in checkpoint sizing.** Non-indexed
  `.safetensors` files proven to contain only tensors already listed in
  `model.safetensors.index.json` are excluded from loader weight sizing (unless
  a `consolidated*.safetensors` file, draft model, or weight-affecting engine
  option is present), while full checkpoint digests and disk accounting remain
  unchanged. Excluded files are shown in deployment status.
