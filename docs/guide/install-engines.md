# Install an engine

CapyCTL does not install engines. This page walks through installing one
yourself, in its own Python virtual environment, on Linux with one NVIDIA GPU,
then registering it with CapyCTL. Pick the engine you want; you can install
more than one, each in its own environment.

| Engine | Versions this release knows | Environment used below |
|---|---|---|
| vLLM | 0.35.0, 0.34.0, 0.33.0 (source-audited; `CUSTOM yes` pending live qualification), 0.32.0, 0.31.0, 0.30.0, 0.29.0 | `~/venvs/vllm` |
| SGLang | verified: 0.5.22, 0.5.21, 0.5.20; recipe below: 0.5.23 (unverified) | `~/venvs/sglang` |
| TensorFold | 0.6.6, 0.6.5, 0.6.3, 0.6.2, 0.6.1, 0.6.0 | `~/venvs/tensorfold` |
| TensorFold native | 1.2.6 (compatibility target; not certified) | Complete release archive |
| llama.cpp | v1.1.0 (newest audited), v1.0.0, v0.9.0, v0.7.0, v0.6.0 (every build lists as `CUSTOM yes` pending live qualification) | `~/llama.cpp` (a build, no environment) |
| TensorRT-LLM | Not supported by CapyCTL | retained instructions below |

Another version still runs, but `capyctl engine detect` shows it as
`CUSTOM yes` ([Custom builds](engines.md#custom-builds)). Pin the version as
shown to get one CapyCTL knows.

## Before you start

1. Check the GPU and driver:

   ```bash
   nvidia-smi --query-gpu=name,compute_cap,driver_version --format=csv
   nvidia-smi
   ```

   The first command prints the GPU's name, compute capability and driver
   version. The header of the second shows `CUDA Version` (`CUDA UMD Version` on
   newer drivers), the newest CUDA the driver supports. Every install below uses CUDA 13.0 builds of PyTorch, so it
   must read 13.0 or higher; if it does not, update the driver first
   ([CUDA release notes](https://docs.nvidia.com/cuda/cuda-toolkit-release-notes/)
   list the minimum driver for each CUDA version).

2. Compute capability: vLLM needs 7.5 or higher. TensorFold needs 8.9 or
   higher (RTX 40 and 50 series, Hopper, Blackwell, DGX Spark's GB10) and
   refuses older GPUs at startup.

3. Install `uv`, which creates the environments and their Python
   ([uv installation](https://docs.astral.sh/uv/getting-started/installation/)):

   ```bash
   curl -LsSf https://astral.sh/uv/install.sh | sh
   ```

   The commands below ask `uv` for Python 3.12 and let it download that Python,
   so the system Python does not matter.

4. Disk space: each environment takes several gigabytes (about 6 GB for vLLM,
   9 GB for SGLang and 5 GB for TensorFold on x86-64), plus `uv`'s download
   cache in `~/.cache/uv`. Models need their own space in `~/models`.

5. Architecture: the same commands work on x86-64 and on ARM64 (aarch64), such
   as a DGX Spark. vLLM, SGLang's kernels and PyTorch 2.13.0 publish wheels
   for both, and so does the PyTorch CUDA 13.0 index.

## vLLM 0.35.0, 0.34.0, 0.33.0, 0.32.0, 0.31.0, 0.30.0 or 0.29.0

1. Create the environment:

   ```bash
   uv venv --python 3.12 --seed --managed-python ~/venvs/vllm
   ```

2. Install vLLM (for an earlier version, write `vllm==0.34.0`, `vllm==0.33.0`,
   `vllm==0.32.0`, `vllm==0.31.0`, `vllm==0.30.0` or `vllm==0.29.0` with
   `--torch-backend=cu130`):

   ```bash
   uv pip install --python ~/venvs/vllm/bin/python vllm==0.35.0 --torch-backend=auto
   ```

   vLLM 0.35.0 moves its default CUDA wheels from CUDA 13.0 to CUDA 13.2.1
   (confirm `nvidia-smi` reports a driver supporting CUDA 13.2 or newer before
   installing; `--torch-backend=auto` selects the matching PyTorch index).
   Official vLLM 0.35.0 Docker images default to Python 3.14, while the PyPI
   and release wheels remain `cp38-abi3` (`>=3.11,<3.15`), so Python 3.12
   virtual environments still work.
   vLLM 0.35.0, 0.34.0 and 0.33.0 use PyTorch 2.14.0; the earlier releases
   listed here use PyTorch 2.13.0. Version 0.35.0 requires torchvision 0.29.2,
   torchaudio 2.11.1, torchcodec >= 0.16, FlashInfer 0.7.6.post1 and
   transformers >= 5.16.1 and < 5.26.0 (0.34.0 requires CUDA 13.0,
   torchvision 0.29.0, torchaudio 2.11.0, torchcodec >= 0.14, FlashInfer 0.7.3
   and transformers < 5.23.0).
   Both 0.34.0 and 0.35.0 require OpenTelemetry API, SDK and OTLP exporter
   >= 1.45.1, while LMCache 0.5.x caps `opentelemetry-api` at <= 1.40.0.
   LMCache 0.6.0rc1 lifts that cap (`opentelemetry-api >= 1.20.0`) and resolves
   cleanly with vLLM 0.34.0 and 0.35.0 (`--prerelease=allow`; verify the CUDA
   13.0 wheel live on vLLM 0.35.0's CUDA 13.2 environment or build from source
   against vLLM's installed torch). LMCache 0.5.8 stays paired with vLLM 0.33.0
   and SGLang 0.5.23. Do not downgrade OpenTelemetry or bypass the resolver.

3. Check it:

   ```bash
   ~/venvs/vllm/bin/vllm --version
   ```

   It prints the version, for example `0.35.0`. This release is source-audited but
   not yet live-qualified; it still shows `CUSTOM yes`. CapyCTL runs vLLM
   for chat, embeddings and decision models; readiness checks the endpoint
   for the deployment's API.

vLLM's own guide:
[GPU installation](https://docs.vllm.ai/en/v0.35.0/getting_started/installation/gpu/).

## SGLang 0.5.23

1. Create the environment:

   ```bash
   uv venv --python 3.12 --seed --managed-python ~/venvs/sglang
   ```

2. Install the noneditable SGLang wheel, with tracing dependencies and the
   memory saver CapyCTL uses to park models:

   ```bash
   uv pip install --python ~/venvs/sglang/bin/python --prerelease=allow "sglang[tracing]==0.5.23" "torch-memory-saver==0.0.10"
   ```

   This version needs CUDA 13 and installs PyTorch 2.14.1. Install the CUDA
   13.0 toolkit and a C++ compiler separately if absent; the driver alone does
   not provide `nvcc`. Set `CUDA_HOME` to the toolkit directory and include
   `$CUDA_HOME/bin` in `PATH` when building native dependencies. CapyCTL
   records the selected toolkit at registration and uses it for capability
   probes as well as launches.

   Version 0.5.23 remains unverified: detection lists it as `CUSTOM yes`.
   CPU policy coverage is not live qualification. The verified versions
   remain 0.5.20 and 0.5.21.

   Install SGLang as a regular package, never in editable mode (`pip install
   -e`). CapyCTL loads SGLang only from the environment's `site-packages` and
   never runs the `.pth` file an editable install puts there, so `capyctl
   engine add` refuses such an environment with
   `installation_unsupported:editable`. The official `lmsysorg/sglang` Docker
   image installs SGLang this way, from `/sgl-workspace/sglang/python`;
   reinstall it there without `-e` before adding it:

   ```bash
   /opt/sglang/bin/python3 -m pip install --no-deps --no-build-isolation --force-reinstall /sgl-workspace/sglang/python
   ```

3. Check it, and check that PyTorch sees the GPU with CUDA 13.0:

   ```bash
   ~/venvs/sglang/bin/python -c "import sglang; print(sglang.__version__)"
   ~/venvs/sglang/bin/python -c "import torch; print(torch.__version__, torch.version.cuda, torch.cuda.is_available())"
   ```

   The first prints `0.5.23`, the second `2.14.1`, `13.0` and `True` (the
   version can carry a `+cu130` suffix).

SGLang's own guide: [Installation](https://docs.sglang.io/docs/get-started/install).
For DGX Spark, SGLang links
[this guide](https://lmsys.org/blog/2025-11-03-gpt-oss-on-nvidia-dgx-spark/).

## TensorFold 0.6.6, 0.6.5, 0.6.3, 0.6.2, 0.6.1 or 0.6.0

TensorFold builds CUDA kernels the first time it serves, so besides the Python
packages it needs `nvcc`, `ninja` and a C++ compiler. TensorFold's own
instructions for NVIDIA GPUs use NVIDIA's PyTorch container; CapyCTL runs
TensorFold from a plain environment, which is what these steps build.

1. Create the environment:

   ```bash
   uv venv --python 3.12 --seed --managed-python ~/venvs/tensorfold
   ```

2. Install PyTorch and Triton built for CUDA 13.0. TensorFold does not install
   them itself:

   ```bash
   uv pip install --python ~/venvs/tensorfold/bin/python "torch==2.13.0" triton \
     --index-url https://download.pytorch.org/whl/cu130
   ```

3. Install TensorFold from its release tag, and `ninja` (for an earlier
   version, write `@v0.6.5`, `@v0.6.3`, `@v0.6.2`, `@v0.6.1` or `@v0.6.0`). This needs `git`:

   ```bash
   uv pip install --python ~/venvs/tensorfold/bin/python \
     "tensorfold @ git+https://github.com/ashhart/TensorFold.git@v0.6.6" ninja
   ```

4. Provide the CUDA compiler. Either:

   - a system CUDA toolkit with `nvcc`, usually at `/usr/local/cuda`
     (`ls /usr/local/cuda/bin/nvcc` to check; otherwise
     [NVIDIA's CUDA downloads](https://developer.nvidia.com/cuda-downloads)),
     or
   - 0.6.1 and later: NVIDIA's compiler wheels in the environment, matched to
     PyTorch's CUDA 13.0:

     ```bash
     uv pip install --python ~/venvs/tensorfold/bin/python "cuda-toolkit[nvcc,cccl]==13.0.*"
     ```

   The C++ compiler always comes from the system, for example
   `sudo apt install build-essential` on Ubuntu.

5. Check it:

   ```bash
   ~/venvs/tensorfold/bin/tensorfold --version
   ```

   It prints `tensorfold 0.6.6`.

TensorFold's own guide: the
[README](https://github.com/ashhart/TensorFold/blob/v0.6.6/README.md) and
[runbook](https://github.com/ashhart/TensorFold/blob/v0.6.6/RUNBOOK.md)
at the release tag.

## TensorFold native 1.3.7 (qualification pending)

For 0.2.0, use the [compiled 1.3.7 release archive](https://github.com/ashhart/TensorFold/releases/tag/v1.3.7),
not pip. Linux `aarch64` and `x86_64` are published, with baseline CPU
features and glibc 2.28 or later. The runtime needs an NVIDIA driver
exposing CUDA 13, not Python, PyTorch, Triton or a CUDA compiler. The
published packaging requires sm_80, sm_86, sm_110, sm_120 and sm_121 kernels;
Thor support is limited to the stated Qwen text paths, not every model.
Actual archive contents and inference remain live checks.

In a fresh download directory, select the machine's archive and verify it
before extracting it:

```bash
set -eu
case "$(uname -m)" in
  aarch64|x86_64) arch="$(uname -m)" ;;
  *) echo "No supported TensorFold Linux archive for this architecture" >&2; exit 1 ;;
esac
archive="tensorfold-1.3.7-linux-${arch}.tar.gz"
curl -fLO "https://github.com/ashhart/TensorFold/releases/download/v1.3.7/${archive}"
curl -fLO "https://github.com/ashhart/TensorFold/releases/download/v1.3.7/${archive}.sha256"
sha256sum -c "${archive}.sha256"
tar -xzf "$archive"
cd "tensorfold-1.3.7-linux-${arch}"
sha256sum -c SHA256SUMS
bin/tensorfold-native --version
capyctl engine add "$PWD" --name tensorfold-1-3-7
```

The published archive checksums are:

| Architecture | SHA-256 |
|---|---|
| aarch64 | `9487e83d63cc5c12cf86994dffa72960ecdb2b3060516ac4926603a141f39ce3` |
| x86_64 | `3693872fadf625d9ef4527e48b13dd279448f6292ae97e06dcd8407a853469af` |

The release also publishes `.sha256.sig` companions. The recipe checks
checksums, not publisher signatures; obtain any signing-key trust through
an independent channel before treating a signature as authentication.

Keep the complete root, including `lib/libtfgrammar.so`, `VERSION`,
`SHA256SUMS` and any packaged `share` tree. Configure local model storage
and `restart_only` as in [TensorFold native](engines.md#tensorfold-native-1x).
The matching grammar library is loaded for structured requests; replacing
it changes the installation fingerprint. Optional codecs and CUDA
libraries are described in the [runtime requirements](https://github.com/ashhart/TensorFold/blob/v1.3.7/packaging/RUNTIME.md).
CapyCTL refuses config-file indirection, Unix/inherited listeners,
native TP/groups and decision deployments even when upstream serves them.
The earlier 1.2.6 installation remains an uncertified compatibility setup.

This audit read source and published checksum text, not the archive
bytes. The actual 1.3.7 capabilities document and the [TF1–TF14 live checks](../design/adr/0039-tensorfold-1.md#amendment-a2-2026-12-01-native-137-compatibility-not-certification)
remain owed on aarch64 and x86_64. CPU and Fake-engine tests
are not qualification.

## llama.cpp v1.1.0

llama.cpp is a C++ program: CapyCTL runs its `llama-server` binary, built from
the release tag. The build needs `git`, `cmake`, a C++ compiler and a CUDA
toolkit with `nvcc` (`ls /usr/local/cuda/bin/nvcc` to check).

1. Get the release tag:

   ```bash
   git clone --branch v1.1.0 --depth 1 https://github.com/ggml-org/llama.cpp ~/llama.cpp
   ```

2. Build `llama-server` with CUDA. `-DLLAMA_BUILD_IS_DEV=OFF` makes the binary
   report `1.1.0` rather than `1.1.0-dev`; `CMAKE_CUDA_ARCHITECTURES` limits
   the kernels to your GPU (`89` for RTX 40 series, `120a-real` for RTX PRO
   6000, `121a-real` for GB10; leave it out to build for every architecture):

   ```bash
   cd ~/llama.cpp
   cmake -B build -DGGML_CUDA=ON -DLLAMA_BUILD_IS_DEV=OFF \
     -DCMAKE_CUDA_COMPILER=/usr/local/cuda/bin/nvcc -DCMAKE_CUDA_ARCHITECTURES=89
   cmake --build build -j --target llama-server
   ```

   The binary is `~/llama.cpp/build/bin/llama-server`, with the libraries it
   loads (`libllama.so`, `libggml-cuda.so`, ...) beside it. Keep them together:
   CapyCTL fingerprints the binary and those libraries as one installation.

3. Check it:

   ```bash
   ~/llama.cpp/build/bin/llama-server --version
   ```

   It prints a line such as `version: 1.1.0 (build 1, commit 17152752)` on standard error.

4. Get a model as a GGUF file, in a directory of its own under `~/models`,
   for example:

   ```bash
   hf download Qwen/Qwen3-4B-GGUF Qwen3-4B-Q4_K_M.gguf --local-dir ~/models/Qwen3-4B-GGUF
   ```

Do not create `/etc/llama.cpp/config.ini`: llama-server reads it as options, so
CapyCTL refuses to register or start llama.cpp on a machine that has it.

llama.cpp's own guide: the
[server README](https://github.com/ggml-org/llama.cpp/blob/v1.1.0/tools/server/README.md)
at the release tag.

The audited tags are v1.0.0 (`b1b770d9`) and v1.1.0 (`17152752`), compared
with v0.9.0 (`cd959ba`). The build helper accepts both new pins through
`LLAMACPP_TAG`; its default remains unchanged. All of its CMake switches and
the `llama-server` target still exist in both tags. Use a CUDA toolkit that
supports your GPU's architecture; the helper does not install or change it.
Recognition is not qualification: neither 1.x version is in a verified or
certified table. CPU and Fake-engine tests are not qualification. The exact
aarch64 and x86_64 evidence still required is listed in
[the release audit](../design/adr/0029-llamacpp-engine.md#amendment-a2-of-2026-12-01-v100-and-v110-source-audit).

When upgrading from 0.9.0, remove `--defrag-thold` (a deprecated no-op that
1.0.0 removed). Extra shards (`--ple`/`--shard`), tool-authentication bypasses,
private-URL media/proxy access and the browser agent switch are refused.
Dynamic lookup caches are also refused: they write generated request state
outside CapyCTL's retention accounting. Static lookup caches still require
path approval. New FP8 cache storage is `kv_cache_dtype: f8_e4m3`; its model
and backend restrictions are validated by llama.cpp, not certified by the
source audit.

## TensorRT-LLM 1.2.1, 1.3 pre-release or 1.4.0rc1

TensorRT-LLM is **not supported by CapyCTL**.
CapyCTL requires single-process mode,
which leaves `/metrics` iteration statistics empty in 1.2.1 and 1.4.0rc3,
so the KV pool cannot be proven. Registration, local configuration,
deployment admission and launch refuse
`engine_unavailable_in_release:tensorrt_llm`, including custom versions and
deep-park requests. Detection does not offer it. Use another engine.

The installation steps below describe the retained implementation; they do
not enable TensorRT-LLM in CapyCTL.
TensorRT-LLM will be removed in the next minor release.

TensorRT-LLM needs two things outside its environment, installed once by an
administrator:

- Open MPI, which `mpi4py` loads at run time. On Ubuntu 24.04:

  ```bash
  sudo apt-get -y install libopenmpi-dev
  ```

- The CUDA toolkit from NVIDIA's packages: 13.1 for 1.2.1, 13.4 for 1.4.
  The toolkits install side by side.

The steps for 1.2.1 on ARM64 (a DGX Spark); the pre-releases follow the same
shape from their own installation guides:

1. Create the environment:

   ```bash
   python3.12 -m venv ~/tensorrt-llm-1.2.1-venv
   ```

2. Install PyTorch first, then pin it so the wheel cannot replace it:

   ```bash
   ~/tensorrt-llm-1.2.1-venv/bin/pip install torch==2.9.1 torchvision \
     --index-url https://download.pytorch.org/whl/cu130
   echo "torch==2.9.1+cu130" > constraints.txt
   ```

3. Install the wheel by URL with its hash, so nothing else can be substituted:

   ```bash
   ~/tensorrt-llm-1.2.1-venv/bin/pip install -c constraints.txt \
     --extra-index-url https://pypi.nvidia.com/ \
     "tensorrt_llm @ https://pypi.nvidia.com/tensorrt-llm/tensorrt_llm-1.2.1-cp312-cp312-linux_aarch64.whl#sha256=4c4cf7c00e0e54fe1038ffeb4247b66664d585d054c67810ce04d1c7a018f57a"
   ```

   The extra index supplies its NVIDIA dependencies (`tensorrt`, `nvidia-*`).

4. Check it without importing it (an import starts MPI and CUDA):

   ```bash
   ~/tensorrt-llm-1.2.1-venv/bin/python -I -c \
     'import importlib.metadata as m; print(m.version("tensorrt_llm"), m.version("torch"))'
   ```

   It prints `1.2.1 2.9.1+cu130`.

5. Get a Hugging Face checkpoint in BF16 into a directory under `~/models`.
   TensorRT-LLM on CapyCTL serves full-attention decoders; a model with
   sliding windows, latent attention or recurrent layers is refused
   (`kv_geometry_unsupported`).

On its first start FlashInfer may download prebuilt kernels over the network.
CapyCTL allows these downloads.

Register it by naming `~/tensorrt-llm-1.2.1-venv/bin/trtllm-serve`
([TensorRT-LLM](engines.md#tensorrt-llm)).

## Register it with CapyCTL

1. Find it:

   ```bash
   capyctl engine detect
   ```

   Environments in `~/venvs` are found without options; the `VERSION` column
   should show the version you installed and `CUSTOM` should read `no`.

2. Add it:

   ```bash
   capyctl engine add ~/venvs/vllm
   ```

   Name `~/venvs/sglang` or `~/venvs/tensorfold` for the others, or the
   `llama-server` binary (`~/llama.cpp/build/bin/llama-server`) for llama.cpp.
   [Add an engine](engines.md) shows what it prints.

   `engine add` writes `engines.yaml` beside the role's config file, not under
   `--state-dir`. For a separate test setup, set both `--config` (or
   `XDG_CONFIG_HOME`) and `--state-dir`, and give the CLI and the running role
   the same ones.

3. Run a first model: [First model on each engine](engines.md#first-model-on-each-engine)
   has a deployment file and a request for each engine. More deployment files,
   each with the engine version, GPU and numbers it was measured with, are in
   [capyctl-recipes](https://github.com/edurdias/capyctl-recipes).

## Troubleshooting

- **PyTorch built for the wrong CUDA.** `torch.version.cuda` prints something
  other than `13.0`, or `torch.cuda.is_available()` prints `False`: the
  environment has a CPU or other-CUDA PyTorch. Create the environment again and
  install with the commands above; for vLLM keep `--torch-backend=cu130`.
- **`toolchain_missing` from `engine add` (TensorFold).** `nvcc`, `ninja` or a
  C++ compiler is missing where the engine looks: the environment's `bin`, the
  CUDA toolkit's `bin`, `/usr/local/bin`, `/usr/bin`, `/bin`. The message names
  which one. Install it (step 3 or 4 of TensorFold), or set `CUDA_HOME` to a
  toolkit that has `nvcc`, then add the engine again. CapyCTL does not use your
  shell's `PATH` for this. See [exit codes and errors](errors.md).
- **`CUSTOM yes`.** The installed version is not one this release knows,
  usually because the install was not pinned and took a newer release. Install
  the pinned version, or keep it and register it under its own name
  ([Custom builds](engines.md#custom-builds)).
- **TensorFold's first start is slow.** It compiles its kernels; CapyCTL allows
  up to 30 minutes, and later starts reuse the build.
- **SGLang permissions warning in the engine log.** The environment is group-
  or world-writable; `chmod -R go-w ~/venvs/sglang` clears it
  ([errors](errors.md)).
- **`installation_unsupported:editable` from `engine add`, or on a start
  with `capyctl start standalone`.** SGLang is installed in editable mode, as
  in the official `lmsysorg/sglang` image: its package is in a source
  checkout, reached only through a `.pth` file CapyCTL never runs. Reinstall
  it without `-e` (step 2 of SGLang), then add the engine again.
- **`engine_import_failed` at the end of the engine log (SGLang).** CapyCTL's
  interpreter could not import SGLang from the environment's `site-packages`.
  On a GPU machine of several this is also how an editable install shows:
  reinstall it without `-e`. Otherwise check that
  `<environment>/bin/python3 -c "import sglang.srt.entrypoints.http_server"`
  succeeds; if it fails, the message names the module that is missing or broken.
  Repair the environment, then start the model again.
