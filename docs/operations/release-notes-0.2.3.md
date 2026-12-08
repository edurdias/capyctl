# CapyCTL 0.2.3

CapyCTL 0.2.3 is a patch release for the 0.2 line with one fix: a llama.cpp
deployment on a discrete GPU that keeps part of its weights in host RAM is no
longer refused for not fitting on the card alone.
Upgrade is a binary replacement. The store schema and migration sequence
(stamp 66) are unchanged from 0.2.0, 0.2.1 and 0.2.2: 0.2.3 adds no migration,
so a store opened or created by 0.2.3 can be opened by those releases again.
Do not open that state with a development build from `main`: a later minor
release may migrate it beyond what any 0.2.x binary can read.

## Remarks for people upgrading

- **A declared llama.cpp split is checked against GPU and RAM together.**
  This applies to a llama.cpp deployment on a discrete GPU that declares both
  `resources.gpu` and `resources.ram` and states a weight offload: a numeric
  `n_gpu_layers`, `--cpu-moe`, a non-zero `--n-cpu-moe` or `--n-cpu-ffn`, or
  `--override-tensor` with a target other than a GPU. 0.2.2 and earlier
  refused it after the first checkpoint measurement with
  `checkpoint_unusable` unless the GPU budget alone held the whole model.
  0.2.3 refuses it only when the two budgets together cannot hold the
  checkpoint, or the checkpoint and a calculable KV cache.
  This replaces the 0.2.1 remark that such splits need a custom engine.
- **The offload has to be stated.** CapyCTL does not read placement from the
  model files. A GGUF that llama.cpp splits between the card and host RAM
  by itself, with no placement option in the deployment, is still checked
  against the GPU budget alone and refused when it does not fit. Name the
  placement in `engine_config.extra_args`.
- **CapyCTL does not estimate what an offload leaves on the card.** With an
  offload stated it trusts the declared GPU and RAM budgets and checks the
  checkpoint against their sum. A layout that offloads very little passes
  this check even when its GPU share exceeds the GPU budget, and a numeric
  `n_gpu_layers` at or above the model's layer count counts as an offload.
  Size `resources.gpu` from a measurement of the layout you run.
- **`capyctl check` follows the same bound.** For such a layout whose source
  directory fits the GPU and RAM budgets together it now answers `fits`
  (estimated) where it answered `unknown`. It still answers `unknown` when
  the directory's total exceeds them, because a directory may hold other
  quantizations.
- **Unchanged:** a deployment with no stated offload, a deployment without
  both budgets declared, `--no-kv-offload` alone (it moves the KV cache, not
  weights), unified-memory machines, and every other engine.
- **Live verification is one machine and one model.** Before these notes
  were finished, a build of this release that differs from the published
  one only in these notes ran on one laptop with an NVIDIA GeForce RTX 4090
  Laptop GPU (16 GB), llama.cpp 1.1.1-dev (commit `8b8662c`) and a two-shard
  GGUF whose second shard, 10.7 GiB, is a single tensor that llama.cpp keeps
  in host RAM. With `--override-tensor per_layer_token_embd.weight=CPU`
  stated, a 23.8 GiB checkpoint declared with 14.5 GiB of GPU and 12 GiB of
  RAM, and a 19.8 GiB checkpoint declared with 11 GiB of GPU and 16 GiB of
  RAM, both reached Ready and answered a chat request, holding 13.7 GiB and
  9.8 GiB of GPU memory by `nvidia-smi`. The first deployment without the
  option was refused as before. `n_gpu_layers`, `--cpu-moe`, `--n-cpu-moe`
  and `--n-cpu-ffn` layouts were not run on a GPU; CPU and Fake-engine tests
  cover them and are not qualification. The
  [0.2.2 limits](../operations/release-notes-0.2.2.md#remarks-for-people-upgrading),
  [0.2.1 limits](../operations/release-notes-0.2.1.md#remarks-for-people-upgrading)
  and [0.2.0 limits](../operations/release-notes-0.2.0.md#remarks-for-people-trying-this-release)
  still apply, apart from the llama.cpp split remark above.
- **What to report:** the command and output, `capyctl --version`, the
  deployment document with secrets removed, the llama.cpp version, the GGUF
  file sizes, and `nvidia-smi` and host memory use once the engine is Ready.

## Fixes

- **llama.cpp CPU offload on discrete GPUs.** Explicitly budgeted discrete-GPU llama.cpp deployments with CPU weight offload (`resources.gpu` and `resources.ram` declared alongside `--override-tensor`, `--cpu-moe`, `--n-cpu-moe`, `--n-cpu-ffn`, or numeric `n_gpu_layers`) now check checkpoint weights against the combined GPU and host-RAM Ready allocation instead of refusing them against GPU memory alone, while still enforcing calculable KV cache bounds and refusing impossible combined budgets ([#337](https://github.com/edurdias/capyctl/issues/337)).
