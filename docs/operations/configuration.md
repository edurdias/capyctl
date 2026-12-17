# Settings reference

Every setting Keystone reads is listed here, with each of the ways to state it.
Every setting of a role document can be stated three ways: in the YAML role
document, on the command line that starts the role, and in the environment.
The settings people change most have their own flag and variable (the tables
below); any setting, including those, can also be named by its YAML path with
`--set path=value` or `KEYSTONE_SET__PATH=value` (see
[Any setting by its path](#any-setting-by-its-path)). One rule decides which wins, for
every setting and every role:

**`--set` > `KEYSTONE_SET__…` > named flag > named variable > YAML document > default**

`keystone config show` prints the value each setting will have and where it came
from (see [Seeing the effective configuration](#seeing-the-effective-configuration)).

Standalone is a server and one host in one process, so a host setting has the
same flag, variable and default in both roles. Its YAML path is the same too:
in a host document it sits at the top level, in a standalone document under
`host:`. A server setting in a standalone document sits under `server:`.

A value that cannot be read (a malformed size, an unknown switch value, a
relative path where an absolute one is needed) is refused with the name of the
flag, variable or field that stated it. It is never replaced by the default.
An empty variable counts as unset, except for the switches `KEYSTONE_DEEP_PARK`,
`KEYSTONE_INSTALLATION_DRIFT` and `KEYSTONE_ENGINE_PORTS`, where an empty value is
refused: an opt-out that was mistyped must not be read as "on".

`keystone validate config --file <file>` checks any document offline;
`--set path=value` checks it with a setting changed, as a start would.

## Files and state

| Setting | YAML | Flag | Variable | Default | Roles |
|---|---|---|---|---|---|
| Role document | (none) | `--config <file>` | `KEYSTONE_CONFIG` | the running role's ([Which role a command uses](#which-role-a-command-uses)), else `<state root>/config/<role>.yaml` | server, host, standalone, `keystone engine` |
| State root | `state_dir` at the top of a standalone document named by `--config` or `KEYSTONE_CONFIG` | `--state-dir <dir>` | `KEYSTONE_STATE_DIR` | `$XDG_STATE_HOME/keystone`, else `~/.local/state/keystone` | every command |
| Role state directory | `state_dir` (server, host); `server.state_dir`, `host.state_dir` (standalone) | `--state-dir <dir>` | `KEYSTONE_STATE_DIR` | `<state root>` (server, host); `<state root>/server`, `<state root>/host` (standalone) | server, host, standalone |
| Registered engines file | role's `state_dir` | `--state-dir <dir>` | `KEYSTONE_STATE_DIR` | `<role state directory>/engines.yaml` | host, standalone, `keystone engine` |
| Registered custom engines file | role's `state_dir` | `--state-dir <dir>` | `KEYSTONE_STATE_DIR` | `<role state directory>/custom-engines.yaml` | host, standalone, `keystone engine` |

For engines files, standalone uses its state root, not the embedded host's
`<state root>/host` subdirectory. After an upgrade, the first role or
`keystone engine add`/`list`/`remove` run copies an older engines file (beside the
role document, or in `~/.config/keystone`) into the state directory once and
leaves the old file unchanged; from then on only the state-directory copy is read.

Every state directory and every ancestor above it must be owned by root or the
service user with no group- or world-write bits (see
[Layout](install.md#layout)). Group-write refuses just like world-write, the
sticky bit is not an exemption, and nesting a private `0700` child under `/tmp`
or `/var/tmp` does not cure its writable ancestor. For a temporary or test
standalone run, use a private directory under your home or service state tree
instead, such as `mkdir -m 700 ~/keystone-test` with
`--state-dir ~/keystone-test/state`.

The role document cannot name itself, so it has no YAML form. The state root
is where Keystone looks for the implicit role document, so its YAML form is read
only from a standalone document named with `--config` or `KEYSTONE_CONFIG` (a
relative path resolves against the document's directory). A server or host
document's `state_dir` is where that role keeps its state; `init server` and
`init host` write it from the state root. As for standalone, `--state-dir`
wins over `KEYSTONE_STATE_DIR`, which wins over the document's `state_dir`; when
one of them overrides the document, the role uses it (its identity under
`<state dir>/identity`) and prints one notice naming what it overrode.
`join host` follows the same rule and takes `--set` like `start host`. A standalone document may state
`server.state_dir` and `host.state_dir` only as `<state root>/server` and
`<state root>/host`. Commands find the role running on this machine under the
state root (see [Which role a command uses](#which-role-a-command-uses)), so
they need the same `--state-dir` or `KEYSTONE_STATE_DIR` as the role.

## Which role a command uses

A command run on a machine uses the role running there; nothing needs to be
set each time. The role document is, first match wins:

| Setting | YAML | Flag | Variable | Default |
|---|---|---|---|---|
| Role a command uses | (none) | `--config <role document>` | `KEYSTONE_CONFIG` | the role running on this machine |

- **On the server machine**, client commands (`list`, `status`, `deploy`,
  `start`, `stop`, `park`, `delete`, `drain`, `revoke`, `invite`, ...) use the
  server's management API.
- **On a standalone machine**, they use the standalone role's.
- **On a host machine**, `keystone engine` and `keystone config show` use the host's
  document. A host has no management API, so a command that needs the server is
  refused with "This machine is a keystone host; run this command on the server".

The role is found under the state root from what it records there: a server's
or standalone role's credentials, the management address it serves on, and,
for a server or host started with `--config` or `KEYSTONE_CONFIG` (as the packaged
units start them), the document it was named with (`<state root>/run/`). A
command therefore needs the same `--state-dir` or `KEYSTONE_STATE_DIR` as the role,
and runs as the same user.

When more than one role keeps its state under the same root:

- a server and a host, or a standalone role and a host: client commands use
  the server or standalone role, since a host has no management API;
- a server and a standalone role: the one that answers is used; when both or
  neither answer, the command is refused, naming both and the `--config` that
  chooses;
- `config show` with more than one role is refused, naming them; choose with
  `--role` or `--config`.

The management API listens on loopback by default on server and standalone
roles. The owner can opt into off-box access with `remote: true` (see below).
Host roles have no management listener.

## Listeners

| Setting | YAML | Flag | Variable | Default | Roles |
|---|---|---|---|---|---|
| Inference address | `listeners.inference.bind` (server); `server.listeners.inference.bind` (standalone) | `--listen <addr:port>` | `KEYSTONE_INFERENCE_ADDR` (`KEYSTONE_STANDALONE_INFERENCE_ADDR` still read, with a warning) | `0.0.0.0:8443` | server, standalone |
| Inference API key required | `listeners.inference.authentication: api_key\|none` (server; `server.` prefix in standalone) | `--no-inference-auth` | `KEYSTONE_INFERENCE_AUTH=none` | `api_key` | server, standalone |
| Management address | `listeners.management.bind` (server); `server.listeners.management.bind` (standalone) | `--management-listen <addr:port>` | `KEYSTONE_MANAGEMENT_ADDR` (`KEYSTONE_STANDALONE_MANAGEMENT_ADDR` still read, with a warning) | `127.0.0.1:7443` | server, standalone, and their client commands |
| Management listener off the box | `listeners.management.remote: true` (server); `server.listeners.management.remote` (standalone) | `--management-remote` | `KEYSTONE_MANAGEMENT_REMOTE` (`true`, `false`, `1`, `0`, `on`, `off`) | `false` (loopback only) | server, standalone |
| Address in sign-in links | `listeners.management.public_address` (server); `server.listeners.management.public_address` (standalone): an origin such as `http://box:7443` or `https://box.tail1234.ts.net` | (none; `keystone open ui --address <origin>` for one link) | (none) | none | server, standalone |
| Server bootstrap and control listeners | `listeners.bootstrap`, `listeners.control` | (none) | (none) | `127.0.0.1:7444`, `:7445` | server |

The inference listener serves every interface by default and requires the
API key; [network access](network-access.md) covers narrowing it, the key,
turning the key off (a warning is printed on a non-loopback address) and a TLS
reverse proxy. A server or standalone document that still states the old
default `127.0.0.1:8443` is updated once on the first start of 0.1.0
([install](install.md#upgrading-to-010)).

The management address stays on loopback (any port) unless `remote` is set;
with `remote`, `bind` may be any address with a port, such as `0.0.0.0:7443`
or a Tailscale address, and the [web UI](../guide/web-ui.md) and the
management API are reachable there over plain HTTP
([network access](network-access.md#web-ui-off-the-machine)). From another
machine only a signed-in browser is accepted; the admin token works only from
the machine itself. `public_address` names the origin a browser uses when it
is not the bind address, as with `tailscale serve`, and is the address
`keystone open ui` puts in sign-in links. `remote` and `public_address` are
refused on the inference listener. A host
has no management listener. Each start records the address it serves on in
`<state directory>/run/management-address` (owner-only), and client commands
(`keystone status`, `keystone deploy`, ...) find it from `KEYSTONE_MANAGEMENT_ADDR`, else
that record, else the role document, else the default, so a role started
with `--management-listen` needs nothing more for its clients. The server's
bootstrap and control listeners carry TLS identities and enrollment
addresses that must agree with each other, so they are stated together in
the document (or with `--set`).

## Models and downloads

| Setting | YAML | Flag | Variable | Default | Roles |
|---|---|---|---|---|---|
| Models directory (relative model paths resolve here) | `model_store.path` | `--models-root <dir>` | `KEYSTONE_MODELS_ROOT` | `~/models` | host, standalone |
| Hugging Face and HTTP downloads | `model_sources.huggingface`, `model_sources.http` (`allowed` or `disabled`) | `--model-sources allowed\|disabled` (both kinds) | `KEYSTONE_MODEL_SOURCES` (both kinds) | `allowed` | host, standalone |
| Cap on all downloaded models | `model_sources.max_bytes` | `--model-sources-max <size>` | `KEYSTONE_MODEL_SOURCES_MAX` | `500GiB` | host, standalone |
| Where downloads are kept | `model_sources.path` | `--model-sources-path <dir>` | `KEYSTONE_MODEL_SOURCES_PATH` | the models directory (`~/models/sources`) | host, standalone |
| Hugging Face endpoint for downloads | `model_sources.huggingface_endpoint` (`https://`) | `--hf-endpoint <url>` | `KEYSTONE_HF_ENDPOINT`, else `HF_ENDPOINT` | `https://huggingface.co` | host, standalone |
| Plain `http://` URLs for HTTP downloads | `model_sources.plain_http` (`allowed` or `disabled`) | `--model-sources-plain-http allowed\|disabled` | `KEYSTONE_MODEL_SOURCES_PLAIN_HTTP` | `denied` (HTTPS only) | host, standalone |
| Hugging Face endpoint for pinning `hf:` references | the role document's `model_sources.huggingface_endpoint` | `--hf-endpoint <url>` on `deploy model` | `KEYSTONE_HF_ENDPOINT`, else `HF_ENDPOINT` | `https://huggingface.co` | `keystone deploy model` |
| Trust a local checkpoint's declared digest without a full read | `checkpoints.trust_declared_digest` | `--trust-declared-digest true\|false` | `KEYSTONE_TRUST_DECLARED_DIGEST` | `false` | host, standalone |
| Hosts downloads may come from | `model_sources.allowed_hosts` | (none) | (none) | any | host, standalone |

`deploy model` pins an `hf: owner/repo` reference without a commit to the
commit it names now. The endpoint it asks follows the same rule; its YAML layer
is the host or standalone document named by `--config` or `KEYSTONE_CONFIG`, else
the standalone document under the state root. A loopback `http://` mirror is
accepted there; a host downloads over `https://` only. `allowed_hosts` is a
list, which has no flag or variable form: state it in the document.

### Selecting model source files

`model.source.huggingface.files` is an optional list of allow patterns for
downloads, not a memory-sizing override. Patterns match whole
repository-relative file paths, case-sensitively. `*` matches any run of
characters, including `/`; `?` matches one character. Character classes are
not supported. At most 256 patterns are allowed, each at most 256 bytes.
A directory name alone, such as `original`, does not recursively select its
contents. Metadata is not automatically included. Omitting `files`, or using
an empty list, downloads the whole repository. The `hf:` shorthand cannot carry
`files`; use the explicit `model.source.huggingface` form below. Changing the
patterns changes the source-store directory and requires a fresh download.

For example, a loader that needs these root files could use:

```yaml
model:
  source:
    huggingface:
      repo: org/model
      revision: <40-character commit>
      files:
        - config.json
        - generation_config.json
        - special_tokens_map.json
        - tokenizer*
        - chat_template.jinja
        - model*.safetensors
        - model.safetensors.index.json
        - mtp.safetensors
```

This is illustrative, not a universal loader file list. Check the repository
and loader before filtering: include all required configuration, tokenizer,
template and weight files, including MTP weights when required. The
`model*.safetensors` pattern also matches paths beginning with `model` that
contain `/`; it is not a root-only glob. Add other required files explicitly.
Checkpoint identity and source-store disk accounting cover every materialized
file. All recognized weight files remain counted, regardless of whether a
root safetensors index names them.

When a valid root `model.safetensors.index.json` of at most 32 MiB names safe
relative shard paths, transient diagnostics can summarize other recognized
weight files by their total count and bytes and list at most the three largest.
These files are not necessarily duplicates or unused by the engine. Listed
paths are relative, limited to 256 bytes and contain only ASCII letters,
digits and `._-/+=@`; other names are counted but not listed. The serialized
diagnostic is limited to 4096 bytes. Missing, empty, malformed, oversized or
unsafe indexes produce no outside-index diagnostic. Missing referenced shards
do not prevent describing files outside the named set. Diagnostics never change
measured weights, and malformed diagnostics do not reject a measurement.
Diagnostics are computed only for control-plane sizing and digest measurement,
not during launch, wake or park verification.

If the derived KV cache is not positive, the refusal names the actual
`request_bytes`, `weight_bytes`, `margin_bytes` and
`derived_kv_cache_bytes`, all in bytes. `weight_bytes` means the weights this
instance is sized with, not necessarily the whole checkpoint's weight total.
Its stored diagnostic remains visible in refusal status. For a Hugging Face
source, consider selecting files only after checking everything the loader
needs. For any source, adjust memory
limits or placement as needed, then reapply the deployment document for fresh
sizing. Existing recorded revisions are not rewritten.
`checkpoint_unusable` remains the checkpoint refusal code.

### Speculative draft sources

A deployment may declare its speculative drafter's weights as a source of
their own, `model.draft`, in the deployment document only (deployment fields
are YAML-only, as every other deployment field). It takes every spelling
`model.source` takes (`{type: huggingface, ...}`, `{http: {url, sha256}}`,
`{local: {path}}`) and the model's shorthands (`draft: drafts/d` for a local
path relative to the models directory, `draft: {hf: owner/repo@<commit>}`,
which `deploy model` pins like the model's). It is validated like
`model.source` (pinned commit or SHA-256, HTTPS, `secret://` token
references) and needs the host's `model_sources` policy like the weights. A
remote drafter is downloaded and verified into the sources store beside them
and the deployment activates once both copies are verified; its weights are
counted with the checkpoint's. Keystone passes the drafter's directory itself
(or, for `llama.cpp`, the resolved GGUF file path), so no `approved_paths`
entry is needed for it:

| Engine | What Keystone passes | What the deployment's engine arguments still say |
|---|---|---|
| SGLang | `--speculative-draft-model-path <dir>` | `--speculative-algorithm` (required); no draft path of their own |
| vLLM | `model: <dir>` merged into the deployment's `--speculative-config` | a `--speculative-config` with `num_speculative_tokens` (and the method), approved as before; no `model` of its own |
| TensorFold | `--drafter <dir>` instead of `--drafter none` | neither `--drafter` nor `--no-drafts` |
| llama.cpp | `--model-draft <gguf-file>` (selected automatically when a single GGUF or split set exists, or via `engine_config.llamacpp.draft_gguf_file`) | no `-md`, `--model-draft`, or `--spec-draft-model` of their own |

```yaml
model:
  source: {huggingface: {repo: org/model, revision: <40-character commit>}}
  draft: {http: {url: https://example.com/draft.tar, sha256: <64 hex>, archive: tar}}
```

`speculation: off` is an optional deployment-only field. It declares real
no-speculation intent, including built-in MTP: a `model.draft` or enabling
engine argument in either the deployment or the runtime profile is a conflict,
not silently overridden. Only `off` is accepted. Omission preserves existing
behavior and revision identity. llama.cpp renders `--spec-type none` for this
explicit choice; all other `--spec-type` choices remain operator-owned.
TensorFold renders `--no-drafts`. A fixed TensorFold
`--drafter none` conflicts with off because it does not disable checkpoint MTP.
When the field is absent, the Python line still renders `--drafter none` only
when neither `--drafter` nor `--no-drafts` is supplied; the native
line renders no draft option and leaves checkpoint MTP enabled unless explicitly
disabled, and refuses `--drafter`.
Unsupported engine paths refuse the guarantee.

An advisory `drafters.yaml` in the recipes repository can record compatible
choices and scoped measurements. The local `show drafters`, `validate drafters`,
`compare drafters` and `generate deployment` commands read it without downloads
or activation; see [Choose a drafter explicitly](../guide/deploy.md#choose-a-drafter-explicitly).
Keystone owns its schema at `schemas/drafters.schema.json`. Performance evidence
does not confer quality approval or change a running deployment.

## Engine installation

These describe the role's own engine installation. One executable is published
as the runtime profile `local`; several as `local-vllm`, `local-sglang`,
`local-tensorfold` and `local-llamacpp`. On a
host the profile is added to the document the host publishes, beside the
profiles in `runtime_profiles` and the ones registered with `keystone engine add`;
a name stated twice is refused. The switches below apply to the `local`
profiles only: a declared or registered profile states its own `security`
block.

| Setting | YAML | Flag | Variable | Default | Roles |
|---|---|---|---|---|---|
| vLLM executable | `local_engine.vllm` | `--vllm-bin <path>` | `KEYSTONE_VLLM_BIN` | none | host, standalone |
| SGLang interpreter | `local_engine.sglang` | `--sglang-bin <path>` | `KEYSTONE_SGLANG_BIN` | none | host, standalone |
| TensorFold executable (a 0.6 venv's `bin/tensorfold`, or a native release's `bin/tensorfold-native`) | `local_engine.tensorfold` | `--tensorfold-bin <path>` | `KEYSTONE_TENSORFOLD_BIN` | none | host, standalone |
| llama.cpp `llama-server` binary | `local_engine.llamacpp` | `--llamacpp-bin <path>` | `KEYSTONE_LLAMACPP_BIN` | none | host, standalone |
| Build fingerprint | `local_engine.build_fingerprint` | `--engine-fingerprint <text>` | `KEYSTONE_ENGINE_FINGERPRINT` | what `<engine> --version` prints | host, standalone |
| Host-fixed vLLM arguments | `local_engine.args` (a list) | `--engine-args "<args>"` | `KEYSTONE_ENGINE_ARGS` (space-separated) | none | host, standalone |
| KV cache of generated deployments | `local_engine.kv_cache` | `--kv-cache <size>` | `KEYSTONE_KV_CACHE_BYTES` | `16GiB` (unified), sized from the GPU (discrete) | standalone |
| Deep parking | `local_engine.deep_park: on\|off` | `--deep-park on\|off` | `KEYSTONE_DEEP_PARK` | `on` | host, standalone |
| Run checkpoint-supplied Python (`trust_remote_code`) in the role's own engine (an `engine add` profile takes `--allow-remote-code`) | `local_engine.trust_remote_code` | `--trust-remote-code true\|false` | `KEYSTONE_TRUST_REMOTE_CODE` (`1` or `true`) | `false` | host, standalone |
| When the installation's files change | `local_engine.installation_drift: warn\|refuse` | `--installation-drift warn\|refuse` | `KEYSTONE_INSTALLATION_DRIFT` | `warn` | host, standalone |
| Keystone's runtime directory | `runtime_dir` | `--runtime-dir <dir>` | `KEYSTONE_RUNTIME_DIR` | the managed copy in `<state dir>/runtime` | host, standalone |
| Engine port range (loopback) | `resource_policy.endpoint_port_range` (`start`, `end`) | `--engine-ports <start-end>` | `KEYSTONE_ENGINE_PORTS` (`KEYSTONE_STANDALONE_ENGINE_PORTS` still read, with a warning) | `8100-8199` | host, standalone |
| CUDA toolkit for engine kernel builds (vLLM's FlashInfer, TensorFold's first start) | `local_engine.cuda_home` | `--cuda-home <dir>` | `KEYSTONE_CUDA_HOME` | none (the engine PATH stays minimal) | host, standalone |

A host generates no deployment of its own, so `--kv-cache` exists only on
`start standalone`; on a host, `local_engine.kv_cache` is refused and each
deployment states `engine_config.memory.kv_cache`. SGLang takes no host-fixed
arguments, so `args` applies to the vLLM and TensorFold profiles only. Name `runtime_dir` only
to run from a directory you maintain yourself; Keystone never writes to it.

A TensorFold profile has a `line`: `python` (TensorFold 0.6, a venv; the
default, so a profile without `line` is a 0.6 profile) or `native` (TensorFold
1.x, a release directory holding `bin/tensorfold-native`). `keystone engine
add` writes it from the installation's form, with the native release's
recorded `native` block (the model families its capabilities document lists,
and whether its `SHA256SUMS` was checked); for the role's own engine the line
follows the file name `--tensorfold-bin` names. The line is part of the
installation's fingerprint: a profile that changes line is drift. The native
line needs no CUDA toolkit, so `cuda_home` does not apply to it
([TensorFold](../guide/engines.md#tensorfold)).

**Inkling 2 Mini on a pinned SGLang build.** Interpreter selection does not
qualify the build. Noneditable PR installations can register as uncertified
SGLang, including version `0.0.0.dev1+g92e894ef9`; editable installs still
refuse. Apply loader patches to installed package files before registering,
not just retained source.
The pinned PR changes mandatory `ServerArgs` fields: the current protected
wrapper's core check/mapping is incompatible. Registration with parking
disabled can succeed, but protected startup remains blocked until that
runtime API is supported; do not bypass the core check.

Use `residency: restart_only`, an explicit context such as
`engine_config.context_length: 262144`,
`engine_config.sglang.reasoning_parser: inkling`, and
`engine_config.sglang.tool_call_parser: inkling2`. Auto parser selection
stays unknown. Readiness/wake disable reasoning with
`chat_template_kwargs.reasoning_effort: "none"`. Parking tiers refuse.

Byte-grant accounting requires BF16 KV, page size 128 and SWA/full ratio 0.1;
the optional bundled DSpark draft uses eight verification tokens. It
distinguishes 24 weight layers from 48 cache visits, eight global and forty
local caches, convolution state and the draft's caches. Unknown shapes or
precision refuse. With a fixed share, actual native pool capacity stays
unknown until reported; a declared context is not a fit guarantee. See
[the looped-cache memory analysis](../design/adr/0014-deployment-engine-configuration.md#amendment-a26-inkling2-looped-visit-caches-262)
for formulas, measured sizes, registration and live gates.

Engine tuning such as vLLM's loader under deep parking
(`engine_config.vllm.safetensors_load_strategy`: `eager` or `lazy`) is a deployment
setting, written in the deployment file like every other `engine_config` field.
Left unset, a deep-parking deployment loads with `eager` on every machine (faster to
wake). `lazy` holds far less memory on unified memory while loading, running and
parked, but starts and wakes slower, and on vLLM 0.30 with Qwen3.8-27B NVFP4 its
wake took over two minutes to reload the weights and did not complete. A
deployment that does not park gets no loader choice from
Keystone either way. See
[Add an engine](../guide/engines.md#vllm-weight-loading-while-parking).

`engine_config.max_concurrent_requests` also sets the router's total
in-flight request bound **per deployment**, shared by all its instances, for
chat, decisions, embeddings and extractions. When unset, that router bound is 32, even
when the engine's default parallelism is smaller. The declared count applies
both below and above 32, to standalone and remote deployments. Host-fixed
engine arguments and reported engine load do not change this admission bound;
the engine can queue requests within it. Additional requests wait under the
host's `resource_policy.queue` limits, or receive `429 queue_full` when no
waiting is allowed. The management load read shows this as
`router.in_flight_limit`. A remote host's existing ingress safeguard still
allows at most 64 concurrent forwards in total across deployments.
The server owns the deployment bound, so this setting needs no new host
capability: a 0.2 server can use it with a supported 0.1 host under the
[version-skew policy](../design/adr/0017-version-skew-and-capability-gating.md).

### Installation jobs

`keystone engine install`
([Prepare an engine](../guide/engines.md#prepare-an-engine)) takes these from
the role that runs the job. A flag on `start host` or `start standalone` wins
over the variable, which wins over the role document. The role resolves them
when it starts and checks them at each installation request: a wrong value
refuses that request and does not stop the role from starting. To change one,
restart the role.

| Setting | YAML | Flag | Variable | Default | Roles |
|---|---|---|---|---|---|
| Exact Python version for `python_wheel` installations, such as `3.12.13` | `engine_install.python.version` | `--install-python-version <version>` | `KEYSTONE_INSTALL_PYTHON_VERSION` | none | host, standalone |
| Absolute path of that interpreter | `engine_install.python.executable` | `--install-python-executable <path>` | `KEYSTONE_INSTALL_PYTHON_EXECUTABLE` | none | host, standalone |
| Directories searched for host build tools | `engine_install.tool_directories` (a list) | `--install-tool-directories <dir:dir>` | `KEYSTONE_INSTALL_TOOL_DIRECTORIES` (a `:`-separated list) | `/usr/bin` and `/bin` | host, standalone |

In a host document the block is at the top level; in a standalone document it
goes under `host:`.

```yaml
engine_install:
  python: {version: "3.12.13", executable: /usr/bin/python3.12}
  tool_directories: [/usr/bin, /bin]
```

An empty value states nothing, in any of the three forms. A block of the
wrong shape, such as a list where text belongs or an unknown key, is refused
when the role starts, like any other malformed document.

Set both Python settings or neither; one without the other, or a relative
path, refuses the request with `python_unavailable`. The version must equal
the installation file's `python.version`. Without them a standard-mode
`python_wheel` preview is refused. Keystone does not search for an interpreter;
the confirmed job runs the named one and compares its version before
building. Strict mode uses the interpreter in its lock instead.

The tool directories become the job's `PATH`. Each must be an absolute path.
When the confirmed job starts, each must be an existing directory owned by
root or by the role's user, and not writable by group or others. Strict mode
also needs them under `/usr`, `/bin`, `/sbin`, `/lib` or `/lib64`.

`keystone engine install --file engine.yaml --preview` runs on the CLI's
machine without a role, so it reads no role document. It takes the
interpreter from `--python-version` and `--python-executable`, else from the
two Python variables in the shell's environment, and ignores the tool
directories.

Installations go under `$XDG_DATA_HOME/keystone/engine-installs`, by default
`~/.local/share/keystone/engine-installs`, one directory per operation. The
directory must be inside the home of the role's user; otherwise the request
is refused with `install_root_unavailable`. The role's ceilings for one job
are fixed: 12 GiB of memory, no swap, 2 CPUs, one hour, 30 GiB of disk and 256
processes. A file can ask for less, not more.

### Buffered inference request bodies

`resource_policy.queue.max_buffered_bytes_total` in a host document
(`host.resource_policy.queue.max_buffered_bytes_total` in standalone YAML)
defaults to 64 MiB. The router selects the smallest bound across hosts' current
durable queue policies; there is no separate router setting. Values above
512 MiB are invalid (the previous configuration ceiling was 1 GiB).
The effective bound limits one original request and the aggregate original
request bodies buffered by a host across all inference kinds and deployments,
with at most 64 concurrent host requests.
The host sets aside bytes before reading and keeps them charged through forwarding.
If the bound is B, raw-body exposure is at most B + 256 KiB, not 64 times B:
authenticated forwarding may add at most 4 KiB per request for wire rewriting.
Without the original-byte header, wire bytes are charged; an unknown declared
length reserves B. The hard maximum is 512 MiB + 256 KiB, preserving the former
64 times 8 MiB raw-body budget plus that bounded allowance. JSON parsing and
serialization add O(B) working memory; this is not a total-RSS limit.
On a shrink, existing buffered bodies remain charged; new reads must fit the new
budget as existing requests drain. Nothing new is retained about request content.

When both peers advertise `inference_body_limits`, the existing authenticated
bidirectional mTLS host session sends the live bound and receives an
acknowledgement after the host applies it. Configuration refresh also updates
connected hosts; the router uses the confirmed bound conservatively while
an update is in progress and does not use a higher limit before acknowledgement.
These messages are ephemeral, not a separate persisted host setting.
A new server with an older host refuses requests above that host's 8 MiB
limit before forwarding, with HTTP 413 `request_too_large` naming the host
limit. A new host with an older server keeps 8 MiB. Host transport refusals
are `request_too_large` with the actual limit; genuine engine 413 responses
remain `engine_rejected`.

`engine_config.cuda_graphs` keeps its boolean behavior: `false` disables
graphs (both prefill and decode for SGLang); `true` or omission leaves the
engine's native graph policy in place. SGLang also accepts
`cuda_graphs: {prefill: false, decode: true}`. Both keys are required booleans:
`false` disables only that phase with `--disable-prefill-cuda-graph` or
`--disable-decode-cuda-graph` (and its `disabled` backend); `true` leaves that
phase's native policy unchanged. All four combinations are accepted.
Other engines refuse the object form. The phase switches and backends remain
owned by this typed field and cannot be passed through `extra_args`.
An enrolled host must advertise `cuda_graph_phases` for the object form;
older hosts are refused before the command is sent. Scalar booleans need
no new host capability.

### Fixed engine memory share

For vLLM and SGLang, `engine_config.memory.share: 0.80` reproduces a
recipe's numeric `--gpu-memory-utilization` or `--mem-fraction-static`
without translating it using startup free memory. The field accepts numbers
from 0.01 through 0.99 with at most ten decimal places; it is absent by default.
The raw flags remain refused in `extra_args`.

`memory.request`, `memory.kv_cache` and explicit `resources` cannot be combined
with `share`. Other engine families refuse the field. An explicit
`engine_config.context_length` is required: Keystone reports it as requested,
with actual native KV/state capacity unknown until startup. It derives no
pool caps from this memory ceiling.

**Declare a measured peak; Keystone holds you to it.** Set `memory.startup`
alongside `share` to state the engine's measured peak. Cold and Ready then both
charge that number plus the fixed 1.25 GiB device allowance and any communication
allowance, with no derived request, unified margin or loader placeholder.
A declaration below the old steady estimate is allowed. On unified memory it
covers the shared pool; on a discrete card it covers only the card, while host
RAM keeps its own overhead and residency-dependent weights-copy charge.
Keystone refuses a peak below the checkpoint's measured weights with
`fixed_share_startup_below_weights`, or above domain/card capacity with
`fixed_share_startup_exceeds_capacity`. A sampled peak above the charge fails
before Ready with `fixed_share_peak_exceeds_charge` and stops the owned engine.
Successful measurements are stored as evidence, never used to raise or lower
the declaration on a later start.

Without `startup`, the conservative accounting is unchanged. On unified memory,
the share is charged against the domain's published physical capacity, rounded
upward, never startup free memory or `managed_limit + free_reserve`. Capacity is
system physical total bounded by an effective cgroup-v2 memory limit; a smaller
managed limit does not reduce this basis. Discrete cards retain their policy
ceiling (`managed_limit + free_reserve`), validated against each observed card
total. They add device/communication allowances and separate host RAM; unified
memory adds its unified margin and loader/graph startup placeholders.
A complete charge above the managed limit or current available memory is
refused with the free reserve kept. Launch refuses a missing physical total.
At standalone role startup, a changed unified total creates a new revision from
the stored deployment document, with its charge and admission recomputed; no
owner edit is needed after a reboot. Unchanged totals keep the revision and
fingerprint. The accepted-configuration event records both totals.
A deployment accepted earlier by a separate server instead refuses changed
capacity in either direction with `fixed_share_memory_total_changed`, both totals
and instructions to deploy it again. It never launches using a stale charge.
Because integrated-device profilers read host-wide memory, a proven tighter
cgroup refuses a unified launch with `fixed_share_total_exceeds_ceiling`; a changed
capacity alone does not establish that cause. Missing or stale observations
still refuse. Derived startup placeholders can still be replaced by measured
startup peaks.
With an older server that cannot decode the new reason, the host still refuses:
the server shows `unauthorized`, and the host log names
`fixed_share_memory_total_changed` with redeployment and server-upgrade guidance.
See the [fixed-share memory analysis](../design/adr/0014-deployment-engine-configuration.md#amendment-a25-a-fixed-engine-memory-share-264)
for engine-source semantics and the qualification boundary.

On a discrete GPU, a deployment's `engine_config.memory.request` is the card
memory the engine may use (the weights, the KV cache and a margin of the
weights x 0.10), and the card is charged it plus 1.25 GiB for the engine's CUDA
context and graphs. Its first start is charged `engine_config.memory.startup`
plus the same 1.25 GiB. Left unset, the startup peak is the request, so the
first start is charged the Ready figure until a first run measures the real
peak on the card, whether or not the checkpoint had been measured when the
deployment was accepted. Without a fixed share, a declared `memory.startup`
is the operator's and no measurement replaces it: state it without the CUDA
context, at least the request. With a fixed share, use the measured-peak rule
above instead. A start whose charge on a card is above that card's managed limit is
never admitted there, because a card has no first start that runs alone on the
machine; `keystone validate config --host` and `keystone status deployment` say
so and name the host, the card, the charge and the limit
(`startup.over_limit` in the JSON). They judge the card the revision was
resolved on (the lowest-index GPU, or the first host); placement tries every
allowed host and GPU, so a larger card may still take it. On several GPUs of
one host, each card is charged its Ready figure the same way, and a
speculative deployment gets no graph allowance for its draft model either.
A revision accepted by an earlier release
keeps the startup figure it was accepted with; to start one that shows this,
deploy it with `memory.startup` equal to its request.

**First-start host RAM is separate from the card.** For an unmeasured
discrete deployment, vLLM's eager loader reserves a conservative
`min(weights × 3.6, weights + 32 GiB)` per local worker plus 4 GiB of host
overhead (3 GiB more per worker after the first). vLLM lazy/default and
SGLang use the lighter conservative `weights × 2.25` per worker plus that
overhead: their safetensors loaders map files, but automatic loading can
also deserialize PyTorch checkpoints, and weight bytes do not prove format.
llama.cpp mmap retains the file-backed floor; without mmap it uses the
2.25 factor in one loading process, even across cards. TensorFold keeps its required explicit resources.
The system charge is never below
its existing steady charge; a parked CPU weight backup is not added twice.
These are estimates, not per-format measurements. `validate config --host`
shows the cold system allocation before anything starts.
If the loader needs weights that have not been sized yet, start is refused
with `checkpoint_digest_pending` until the host's stat walk supplies them;
it does not have to wait for the full hash.

An unmeasured system estimate above its managed limit runs alone if the
steady system charge fits, reserving the whole system limit until Ready
(`host_provenance: whole_host` in status). No engine may remain charged on
another card either. Current free RAM and the system free reserve still
have to pass admission. This is not an OS cap: the first measured peak may
exceed the memory set aside. A later measured peak above the limit is refused,
naming the peak, limit and setting to raise
(`host.resource_policy.memory.system.managed_limit` on standalone).
Ordinary declared `memory.startup` and explicit resources retain precedence;
a fixed-share declared peak is the card's part and leaves host accounting
independent. On upgrade, unmeasured discrete first-start charges change;
existing measured peaks, running plans and unified-memory charges do not.

A llama.cpp deployment's settings are `engine_config.context_length` (required:
each request's window), `engine_config.max_concurrent_requests` (the slots, 4 when
not set), `engine_config.kv_cache_dtype` (`f16` when not set) and the block
`engine_config.llamacpp`: `n_gpu_layers` (a count or `all`, the default),
`gguf_file`, `mmproj_file`, and `ple_file` (paths of `.gguf` — or `.gguf_file` for
`ple_file` — inside the model directory), and `draft_gguf_file` (optional `.gguf` file inside `model.draft`);
see [llama.cpp](../guide/engines.md#llamacpp). The role's own
llama.cpp never parks, as a registered one does not, and is refused while
`/etc/llama.cpp/config.ini` exists.

A vLLM deployment on a discrete GPU gets `--gpu-memory-utilization` from its
memory request: the request's share of the card, rounded up to ten-billionths
between 0.01 and 0.99. When Keystone sizes the request (the deployment states
only `engine_config.memory.kv_cache`, or no memory), it uses the weights × 1.10
plus the KV cache, without the historical 75% card floor. A declared
`engine_config.memory.request` renders its own share in the same way.
The KV cache is passed in bytes either way. A request smaller than the weights
plus the KV cache is refused; leave room for the engine's own memory beside
them. State a declared request from the startup peak measured on the card
(`startup.measured`, less 1.25 GiB for the CUDA context). Existing frozen
revisions keep their accepted request; deploy a new revision to derive the
smaller request. **Pending live confirmation on vLLM 0.32.0 and 0.33.0:**
the historical vLLM 0.29 start failure below 0.75 on a 16 GB card remains
unexplained. Unified-memory machines are unchanged: vLLM gets a low fixed
`--gpu-memory-utilization` there and the KV cache in bytes.
A newly derived no-floor request needs an enrolled host advertising
`vllm_device_request_no_floor`; an older host is refused before launch.
An absent launch-plan marker keeps the old derivation on an upgraded host,
so a server-first or host-first upgrade cannot silently change the grant.

A running host or standalone takes its engine and model settings at start. A
live `keystone engine add` or `remove` changes runtime profiles only; any other
change needs a restart.

## Multi-node groups

| Setting | YAML | Flag | Variable | Default | Roles |
|---|---|---|---|---|---|
| Request-stall timeout: a request to a multi-node group, or to a model on several GPUs of one machine, with no first token within it makes the server probe the group's head (or the model) once, and stop it (`group_stalled`, `tp_stalled`) if the probe fails too | `groups.stall_timeout` (server); `server.groups.stall_timeout` (standalone) | `--group-stall-timeout <duration>` (`start server`) | `KEYSTONE_GROUP_STALL_TIMEOUT` | `120s` (`1s` to `3600s`) | server, standalone |
| Peer address: this machine's address on the direct link that group members use | `resource_policy.groups.peer_address` | `--peer-address <ip>` | `KEYSTONE_PEER_ADDRESS` | none (the machine cannot join a group) | host, standalone |
| Rendezvous ports a group head picks from | `resource_policy.groups.rendezvous_port_range` (`start`, `end`) | `--rendezvous-ports <start-end>` | `KEYSTONE_RENDEZVOUS_PORTS` | `25000-25099` | host, standalone |
| Refuse a group when `memlock` or `infiniband` is missing | `resource_policy.groups.require_rdma` | `--require-rdma true\|false` | `KEYSTONE_REQUIRE_RDMA` | `false` | host, standalone |

An idle group or model is never probed: only a request in flight can start the
probe, and requests to a model on one GPU are not watched. Standalone never
runs a group, but it does run models on several GPUs of its machine
([One model on several GPUs](../guide/deploy.md#one-model-on-several-gpus)), so
its value applies to them.

Each setting follows one order: flag, then variable, then YAML, then the
default. The host checks are read, never changed. The `compaction` check never
refuses: it warns with either value of `require_rdma`. `memlock` and
`infiniband` warn by default and refuse only with `require_rdma: true`.

For a group launch Keystone sets `GLOO_SOCKET_IFNAME` to the interface that
holds the member's peer address. It sets no `NCCL_*` variable and passes none
through, so there is no NCCL tuning setting.

A model on several GPUs of one machine is not a group: Keystone pins its
collectives to loopback as for any single-machine launch (`GLOO_SOCKET_IFNAME`
and `NCCL_SOCKET_IFNAME` set to `lo` for vLLM and SGLang, `NCCL_SOCKET_IFNAME=lo`
for llama.cpp) and opens no rendezvous port.

### Tables kept on disk

Some engine options leave part of a model on disk instead of in memory. With SGLang's
`--ple-offload-backend file` or TensorFold's `--ple-on-ssd` in `engine_config.extra_args`
(with `accept_extra_args: true`) or in the engine's own arguments, Keystone charges the
n-gram table of a model such as Qwen3.8-Flash-Next against the models disk, and only the
engine's in-memory cache of it (8 GiB for SGLang, 1 GiB for TensorFold) against memory. vLLM
has no such option. Keystone assumes SGLang's default cache size, so a deployment that also
sets `SGLANG_QWEN4_PLE_FILE_RSS_BUDGET_GB` is refused. SGLang writes its own copy of the table
under its cache directory, which Keystone does not count.

## Engine environment

Engine variables come from two places: the engine profile (every launch with
it) and the deployment (only that deployment, and only names the profile
approves). A deployment value wins over a profile value of the same name. A
custom engine adds a third, lowest one: its manifest's `env`
([Custom engines](#custom-engines)).

| Setting | YAML | Flag | Variable |
|---|---|---|---|
| Profile variables | `env` in the profile | `--env K=V` (repeatable, `keystone engine add`) | `KEYSTONE_ENGINE_ADD_ENV` (`K=V;K=V`) |
| Names a deployment may set | `security.approved_env` in the profile (a name, or a name ending in `*`) | `--approve-env <glob>` (repeatable, `keystone engine add`) | `KEYSTONE_APPROVE_ENV` (`GLOB;GLOB`) |
| Deployment variables | `engine_config.env` in the deployment | `--engine-env K=V` (repeatable, `keystone deploy model`) | `KEYSTONE_ENGINE_ENV` (`K=V;K=V`) |

Between flag and variable, a flag wins for the same name. Any `--approve-env`
replaces `KEYSTONE_APPROVE_ENV` as a whole; the variable is used only when no
flag is given. A name both in the deployment file and on the command line is
refused (`engine_env_conflict:<name>`).

Status and the effective configuration show each name and where it came from,
never its value. Values are stored as written: this is not secret storage.

Keystone owns these names; neither a profile nor a deployment can set them,
whatever an approval says (`engine_env_reserved:<name>`):

- prefixes `NCCL_`, `GLOO_`, `MASTER_`, `KEYSTONE_`, `LD_`, `PYTHON` (except
  `PYTHONUNBUFFERED`), `SMG_`;
- `VLLM_HOST_IP`, `SGLANG_HOST_IP`, `HOST_IP`, `SGLANG_LOCAL_IP_NIC`,
  `SGLANG_DISTRIBUTED_INIT_METHOD_OVERRIDE`, `TF_COMM_BACKEND`, `TF_NCCL_LIB`,
  `PATH`, `PYTHONPATH`, `CUDA_HOME`, `CUDA_VISIBLE_DEVICES`, `HOME`,
  `CUDA_DEVICE_ORDER`, `HF_HUB_OFFLINE`, `TRANSFORMERS_OFFLINE`,
  `VLLM_PLUGINS`, `SGLANG_PLUGINS`, `SGLANG_PLATFORM`, `VLLM_SERVER_DEV_MODE`,
  `VLLM_API_KEY`, `TORCH_EXTENSIONS_DIR`, `TENSORFOLD_CUDA_MEMORY_LIMIT_GB`,
  `TENSORFOLD_NO_UPDATE_CHECK`, `VLLM_PORT`,
  `VLLM_ALLOW_INSECURE_SERIALIZATION`, and the usage-reporting opt-outs
  `DO_NOT_TRACK`, `VLLM_DO_NOT_TRACK` and `VLLM_NO_USAGE_STATS`, which only
  the host's [`engine_telemetry`](#engine-usage-reporting) decides.
- the engines' tracing families `OTEL_*`, `SGLANG_TRACE_*` and `SGLANG_OTLP_*`,
  and `TRACEPARENT` and `TRACESTATE` (in any case), which only the host's
  [`observability.tracing.engines`](#tracing) decides.

On a TensorFold native profile Keystone also owns `TENSORFOLD_MEMORY_RESERVE_GIB`,
and never passes `TENSORFOLD_API_KEY`, `TENSORFOLD_REQUEST_LOG`,
`TENSORFOLD_CUDA_KERNELS`, `TF_CUDA_DEVICE`, `TF_CUDA_SEGMENTS` or
`BRAVE_SEARCH_API_KEY`: a profile or deployment naming one is refused
(`engine_env_reserved:<name>`), with the reason in the message.

Keystone starts every SGLang process with `SGLANG_PLUGINS=keystone-loads-no-plugins`,
a plugin selection that names no plugin, so SGLang loads none. SGLang 0.5.22
installs plugins of its own (from `smg-grpc-servicer`, which it requires);
those are left unloaded, and a launch refuses a plugin from any other package.
`SMG_*` names configure that package, which Keystone does not run.

Names are compared upper-cased. `RUST_LOG`, `TOKENIZERS_PARALLELISM`,
`PYTHONUNBUFFERED`, `MAX_JOBS` and `FLASHINFER_NVCC_THREADS` need no approval.
`MAX_JOBS` and `FLASHINFER_NVCC_THREADS` must be positive integers. The automatic
job limit is
`clamp(floor((availability − pool Ready charge − free reserve) / 11 GiB), 1, CPUs)`.
The pool is unified memory, or the single system (host RAM) domain on a
discrete-GPU machine; Ready allocations on that pool are subtracted in both
cases. Standalone takes the reserve from its current host policy, not the
deployment's stored snapshot; an enrolled host uses its approved host document.
Other starts' promised but not yet resident memory is not plumbed into this
launch layer, so do not run concurrent cold builds on one pool.

An explicit `MAX_JOBS` replaces this automatic budget. Use it only when the
host is known idle and enough memory remains for the pool Ready charge,
reserve and compile jobs. See [registering engines](install.md#registering-engines).

### First-start kernel builds

On 2026-12-02, a GB10 SGLang 0.5.21 sample covering 19 of 97 compilation
units implied 5000–7000 job-seconds for the full build. These are extrapolated
kernel-build estimates, not startup guarantees:

| Compile jobs | Estimated kernel-build time |
|---|---|
| 1 | 83–117 minutes |
| 2 | 42–58 minutes |
| 5 | 17–23 minutes |
| 10 | 8–12 minutes |

Loading, warmup and graph capture add time; even five jobs can exceed a
30-minute window. A separate confirmed two-job GB10 run recorded 1956.880 s
of kernel spans (MoE 1460.242 s, GEMM 439.748 s), graph compilation separately
44.21 s, and initialization 2072.23 s. Compiler RSS reached 22,312,902,656 B;
minimum available host memory was 48,822,788,096 B. This different kernel set
completed below the two-job extrapolation above; neither observation establishes
the same behavior for another engine build or checkpoint.

The vLLM/SGLang derived Initialize window remains
`min(120 s + 10 s/GB + 480 s, 1800 s)`, bounded by the request deadline.
Set `timeouts.initialize` or pass `--initialize-timeout` for an explicit
start window; use `timeouts.wake` for wake. The host setting
`resource_policy.queue.request_deadline` defaults to 1800 s and has a
3600 s maximum. It must permit the requested window; raising it also
increases the inference-request waiting bound.

At one compile job, a cold build needs several starts at the default window.
Keystone does not remove the engine's kernel cache. When that cache is writable
and persistent, each new start continues finished compilation units; an
unfinished unit restarts. Cache existence or reuse is not guaranteed with an
ephemeral or read-only cache. Check the engine's cache location and permissions.
After owned cleanup completes, use `keystone start deployment <name>` again;
the failed operation itself never relaunches automatically.

`kernel_build_timeout` means the last 500 ms poll observed a compiler in the
owned process group at expiry, not readiness or build progress. A build ending
before the deadline gets the generic diagnostic; in-process Triton/NVRTC and
compilers outside the group are missed. Unreadable `/proc` entries and
boot-identity mismatches can hide builds. The observed interval is only the
current contiguous compiler-present span, not total build duration. Generic
tool names or a stuck compiler within the group count; an unrelated external
compiler cannot match.
LMCache `auto` does not retry an observed build timeout without its connector;
ordinary startup failures retain their once-only fallback.

No deadline or release rule changes: resources stay charged until owned
processes are proven gone. Stop during Initialize uses the #300 ownership
checks; peers without `stop_during_initialize` (before 0.2.0-rc.2) may defer
Stop until Initialize settles. Enrolled-server diagnostics remain generic
until a separate wire change. See [error recovery](../guide/errors.md).

## Custom engines

A custom engine is a program Keystone has no integration for, registered with
`keystone engine add --custom <executable> --name <profile> --manifest <file>`
([Add an engine](../guide/engines.md#custom-engines)).

| Setting | YAML | Flag | Variable | Default |
|---|---|---|---|---|
| The manifest | `custom.manifest` in the profile | `--manifest <file>` (`keystone engine add --custom`) | (none) | none; required |
| Confirm without a terminal | (none) | `--yes` | (none) | ask on a terminal; refused `not_interactive` without one |
| Profile variables and the names a deployment may set | `env`, `security.approved_env` | `--env K=V`, `--approve-env <glob>` | `KEYSTONE_ENGINE_ADD_ENV`, `KEYSTONE_APPROVE_ENV` | none ([Engine environment](#engine-environment)) |
| When the installation's files change | `security.installation_drift: warn\|refuse` | `--drift warn\|refuse` | (none) | `warn` |

`keystone engine add --custom` writes the profile to `custom-engines.yaml`,
beside `engines.yaml` in the role's state directory, with the same
first line, `# keystone-document-revision: N`, and the same lock. `engines.yaml`
refuses a profile with `engine: custom`, and `custom-engines.yaml` refuses any
other engine. A profile name is unique across both files and the role's own
document (`profile_exists`). A Keystone older than 0.1.6 does not read
`custom-engines.yaml`, so a downgrade loses the custom engines and keeps every
other engine.

A profile in either place, `custom-engines.yaml` or `runtime_profiles` in a
host or standalone document, has this shape:

```yaml
runtime_profiles:
  basal-serve:
    engine: custom
    revision: 1
    executable: /home/me/basal-2.2.0-venv/bin/basal-serve
    build_fingerprint: "2.2.0"
    args: []
    env: {}
    log_policy:
      max_file_bytes: "16MiB"
      retained_files: 3
    security:
      deep_park: disabled
      trust_remote_code: false
      credential_ref: "secret://engine-key"
      installation_drift: warn
    custom:
      manifest:
        kind: custom_engine
        schema_version: 1
        api: decisions
        version: "2.2.0"
        args: [--mode, eager, --host, "{host}", --port, "{port}", --model, "{model_dir}"]
        health: /health
      manifest_digest: "sha256:<64 hex digits>"
      installation_digest: "sha256:<64 hex digits>"
```

`build_fingerprint` is the manifest's `version`, or `unversioned`.
`security.deep_park` is always `disabled`: a custom engine never parks.
`security.credential_ref` names the engine-key reference and is required on a
custom profile, including one written by hand in the role document (write
`secret://engine-key`); one without it, or with a blank one, is refused
`custom_credential_ref_missing`. Keystone seals a key for every launch, but
renders and sends it only when the manifest uses `{api_key}`: an engine whose
manifest does not gets no `Authorization` header on requests, probes or idle
reads.
`custom.manifest_digest` is the digest of the manifest; a profile whose digest
does not match is refused `custom_manifest_invalid`, and the message gives
the digest the manifest has. `custom.installation_digest`, optional, is the
installation digest `engine add` showed at the confirmation; when it is set, it
is the baseline drift is measured against, and an installation that measures
differently at the role's start is drifted from then on, never taken as the new
baseline. A malformed one is refused `custom_manifest_invalid`. `args` stays
empty: the manifest is the whole command. A profile in the role document is
checked the same way when the role starts; there is no `local_engine` setting,
flag or variable for a custom engine.

The manifest's fields:

| Field | Value | Default |
|---|---|---|
| `kind` | `custom_engine` | required |
| `schema_version` | `1` | required |
| `api` | `chat`, `decisions`, `embeddings`, `extractions` or `videos`: what every deployment on the engine serves; a deployment's `api` must match. Extractions ([Extraction models](../guide/deploy.md#extraction-models)) and videos ([Video models](../guide/deploy.md#video-models)) require a custom engine. | required |
| `field_types` | Distinct names from `text`, `number`, `date`, `time`, `datetime`, `duration`, `list`, `estimate`, `forecast`, stored in this canonical order; required and non-empty for `api: extractions`, refused for every other API (`custom_manifest_invalid`). The set participates in the manifest digest. | required only for extractions |
| `inputs` | Accepted input kinds: for `api: extractions`, optional non-empty subset of `text`, `image`, `pdf` (defaults to all three); for `api: videos`, required non-empty subset of `text`, `image`, `audio`, `video`. Refused for other APIs (`custom_manifest_invalid`). Stored in canonical order and included in the manifest digest. | required for videos; optional for extractions |
| `max_concurrent_jobs` | Simultaneous video jobs per deployment, `1..=16` (default `1`). Allowed only for `api: videos`; refused for other APIs (`custom_manifest_invalid`). | `1` (videos only) |
| `args` | the argument list after the executable, run without a shell; must hold `{host}`, `{port}` and `{model_dir}`, and may hold `{served_name}`, `{context_length}` and `{api_key}` (`{{` and `}}` are literal braces) | required |
| `version` | a version string, shown as the engine's version | `unversioned` |
| `environment` | an absolute directory fingerprinted in place of the default (the executable's virtual environment, else the executable alone) | the default |
| `env` | variables for every launch; values may use the placeholders; a name Keystone sets itself is refused `engine_env_reserved:<name>` | none |
| `health` | a path on the engine's own port that must answer 200 before readiness finishes; required for `api: videos` | required for videos; none otherwise |
| `idle.url` | a path on the engine's own port that reports its running and waiting requests | none: a cancelled request stays counted until the next stop or restart |
| `idle.gauges` | Prometheus gauge names, each present and 0 (summed over its labels) when idle; or `idle.json` instead | one of the two, with `idle.url` |
| `idle.json` | field paths in a JSON object, each present and 0 or `false` when idle | one of the two, with `idle.url` |

No placeholder is allowed in `health` or `idle`, and `{api_key}` only in
`args` and `env` values. A manifest is at most 64 KiB, and an unknown field is
refused (`custom_manifest_invalid`).

Registration shows an extraction manifest's `field_types` and `inputs`, or a
video manifest's `inputs` and `max_concurrent_jobs`, beside `api` for
confirmation. Before downgrading to a release without extraction or video
support, remove every matching custom engine with `keystone engine remove`:
older releases refuse the whole `custom-engines.yaml` file when any manifest
contains unknown fields or APIs, so the role will not start.

**Drift.** `security.installation_drift` works as for every engine: each
launch measures the installation again (for a custom engine, the executable
and its virtual environment with the interpreter, or the manifest's
`environment`), status and the event log show a difference, and the launch is
refused `installation_drift` only under `refuse`. The role's own
`local_engine.installation_drift` does not apply to a custom engine.

**Host capability.** A host of this release declares the capability
`custom_engines`. A server places a deployment on a custom engine only on a
host that declared it; naming any other host is refused
`host_capability_missing:custom_engines`, before anything is sent to it.

## Secrets

A secret is never a command-line flag: flags are visible to every user in the
process list and are kept in shell history. Secrets are protected files that
Keystone writes or reads, or environment variables.

| Secret | File | Variable | Notes |
|---|---|---|---|
| Initial `default` inference key and separate management admin token | standalone: `<state root>/identity/credentials` (owner-only, `api_key:` and `admin_token:` lines), generated on first start; server: `<identity_dir>/server-credentials.json` (owner-only JSON), created by `init server` | (none) | Upgrade imports the existing key once. Revoking it does not rewrite the file. |
| Named inference keys | SHA-256 fingerprints in the server or standalone database | (none) | Manage up to 16 keys with `keystone inference keys` or the signed-in UI. Only creation shows the secret ([named keys](network-access.md#named-keys)). |
| Server enrollment and host identity | `identity_dir` (`<state dir>/identity`) | (none) | Created by `init server` and `join host`. |
| Web UI sessions and sign-in links | the server or standalone database (SHA-256 digests only; the browser holds the session in its `keystone_session` cookie) | (none) | Issued by `keystone open ui` and the sign-in page; replacing the admin token and restarting the role ends them all ([data retention](data-retention.md#web-ui-sessions-and-sign-in-links)). |
| Per-launch engine keys | written by Keystone for each launch | (none) | Never an operator setting. |
| Hugging Face token for a source that names none | `model_sources.huggingface_token_file` (absolute path to an owner-only file) | `KEYSTONE_HF_TOKEN`, else `HF_TOKEN` | The variable wins over the file. The host that downloads reads it; `deploy model` also uses the variable to pin a private repository. |
| Hugging Face token for one source | `model.source.token_ref: secret://<name>` in the deployment (`type: huggingface`), naming `<state dir>/secrets/<name>` on the host (owner-only) | (none) | Wins over the host's default token. |
| A download URL for one source | `model.source.url_ref: secret://<name>` in the deployment (`type: http`, instead of `url`), naming `<state dir>/secrets/<name>` on the host (owner-only) | (none) | For a presigned or otherwise sensitive URL. The deployment, its revision, status and logs hold the reference only; the host reads the URL when it fetches, checks it against its own `model_sources` policy, and verifies the payload against `sha256`. Rotating the file's contents needs no new revision. |

A token file readable by other users is refused, not used.

## Settings without a named flag or variable

These are structured policies (named domains, devices, profiles, labels,
queues) or server policies that must agree with each other, so they have no
flag or variable of their own. State them in the document, or change one for
a run with `--set` or `KEYSTONE_SET__…` (next section), and restart the role.

| Settings | Where |
|---|---|
| Role name, fingerprints | `name`, `hardware_fingerprint`, `environment_fingerprint` |
| Enrollment addresses | server: `enrollment.bootstrap_address`, `enrollment.control_address` |
| Idle, heartbeat, switching and shutdown bounds (unset, an idle timer is off: no idle model is stopped or parked) | server: `lifecycle_defaults`, `control`, `switching.drain_timeout` (standalone: `server.lifecycle_defaults`, `server.switching`); every role: `shutdown.drain_timeout` |
| Response timing header | server: `observability.timing_header` (standalone: `server.observability`) |
| Private ingress | host: `ingress` |
| Memory domains, devices, limits, queues, labels, parked growth | host: `resource_policy` (standalone derives its own: its document accepts `auto` values there, the memory limits `memory.system.managed_limit`, `free_reserve`, `parked_limit` and `host_kv_limit`, `parked_growth_limit`, `endpoint_port_range`, and the `queue` bounds of a host) |
| Runtime profiles | host: `runtime_profiles`; or `keystone engine add` (its own flags: `--name`, `--deep-park`, `--drift`, `--arg`, `--approve-option`, `--approve-path`, `--allow-remote-code`; they write `engines.yaml`, which a host and standalone read alike); or `keystone engine add --custom` with `--manifest` and `--yes`, which writes `custom-engines.yaml` ([Custom engines](#custom-engines)) |
| Load report period | host: `load_report_interval` |
| Activation policy: `on_demand` (default), or `explicit`, under which every deployment that may run on the host starts, stops, parks and wakes only on an operator's action | host: `lifecycle.activation` (standalone: `host.lifecycle.activation`) |
| Engine logs: `files` (default), or `memory`, which keeps each launch's redacted engine output in memory only ([below](#engine-logs)) | host: `engine_logs` (standalone: `host.engine_logs`) |
| LMCache: `auto` (default), or `off`, which keeps LMCache off for every deployment on the machine ([below](#lmcache-and-zero-retention)) | host: `lmcache` (standalone: `host.lmcache`) |
| Retention: `standard` (default), or `zero`: engine logs in memory, no core dumps, no LMCache ([below](#lmcache-and-zero-retention)) | host: `retention` (standalone: `host.retention`) |
| Engines' own usage reporting: `off` (default), or `allow`, which leaves each engine's own default ([below](#engine-usage-reporting)) | host: `engine_telemetry` (standalone: `host.engine_telemetry`) |
| Tracing: off (default) until an OTLP endpoint is named; sampling, the caller's trace context, engine spans ([below](#tracing)) | server and host: `observability.tracing` (standalone: `server.observability.tracing`, and `host.observability.tracing.engines`) |

`lifecycle.activation` follows the server's lifecycle settings: the document,
`--set lifecycle.activation=explicit` on `keystone start host` (or
`--set host.lifecycle.activation=explicit` on `keystone start standalone`), or
`KEYSTONE_SET__LIFECYCLE__ACTIVATION=explicit`
(`KEYSTONE_SET__HOST__LIFECYCLE__ACTIVATION` for standalone); any other value
refuses the start. A host publishes it with its document, so a change takes a
restart. A deployment states the same policy for itself as
`lifecycle.activation` in its own document; deployment fields are document-only,
like `lifecycle.warm`. A deployment is explicit when it or any host it may run
on says so. What that changes, and how it combines with `lifecycle.warm` and an
operator's stop: [Only on your command](../guide/parking.md#only-on-your-command).

### Resource-control ranges

The following host settings are under `resource_policy`. Ranges include both
endpoints. Durations may use units such as `ms` and `s`; validation reports the
resolved milliseconds. Memory limits are integral bytes and may use units
such as `MiB` and `GiB`.
`7.5GiB` is valid; `7.6GiB` has fractional bytes and is refused with a
computed integral-MiB alternative, `7782MiB`. This is a rounded-down
alternative, not an exact conversion or a silently rounded allocation.

| Setting | Allowed range |
|---|---|
| `domains.<domain>.managed_limit` | 1–9,223,372,036,854,775,807 bytes |
| `domains.<domain>.free_reserve` | 0–9,223,372,036,854,775,807 bytes |
| `domains.<domain>.host_kv_limit`, `domains.<domain>.parked_limit` | Unset, or 0–9,223,372,036,854,775,807 bytes |
| `max_parked` | 0–16 |
| `observation_ttl` | 1–10,000 ms |
| `planner_max_states` | 1–65,536 |
| `queue.max_pending_per_deployment` | 0–4,096, and no greater than `queue.max_pending_total`; 0 permits no waiting |
| `queue.max_pending_total` | 1–16,384 |
| `queue.max_buffered_bytes_total` | 1–536,870,912 bytes (512 MiB) |
| `queue.request_deadline` | 1–3,600,000 ms (1 hour) |
| `queue.admission_window` | 1–30,000 ms, and no greater than `queue.request_deadline` |
| `queue.stream_idle_timeout` | 1,000–3,600,000 ms |
| `parked_growth_limit` | `auto`, `off`, 0%–10,000%, or 0–9,223,372,036,854,775,807 bytes |
| `endpoint_port_range.start`, `endpoint_port_range.end` | 1–65,535, with `end` no smaller than `start` |

If `device_sharing` is `exclusive`, every `devices.<device>.sharing` must
also be `exclusive`; a `shared` host may give a device either setting.
These are structural bounds, not a promise that the hardware has room for an
allocation. The usual capacity and admission checks still apply.

Operator messages use MiB below 1 GiB and KiB or bytes below 1 MiB; JSON
byte fields are unchanged. A headroom warning's remaining reserve is what
is still required after unmanaged use absorbs the configured reserve.
A numeric managed-limit suggestion is shown only when current observations
prove it admissible, rounded down to integral MiB; otherwise no numeric
suggestion is appended. Standalone GPU limits are derived, not settable.
This does not promise future admission or change the distinction between
structural capacity validation and current free-memory admission.

Standalone YAML uses `host.resource_policy`: it accepts the queue bounds above,
`endpoint_port_range`, `parked_growth_limit`, and system memory limits under
`memory.system` rather than `domains.<domain>`. Its other controls are derived.
An invalid bound reports the field path, given value and allowed range
([errors](../guide/errors.md#resource-control-validation)); limits are unchanged.

### Engine logs

`engine_logs` says where a host keeps each launch's engine output, after
redaction ([engine logs](install.md#engine-logs-and-troubleshooting)):

- `files` (the default) writes the owner-only log file, rotated at 16 MiB
  with two older files kept, so one launch's log never exceeds 48 MiB.
  Keystone does not delete it.
- `memory` writes no engine log file. The launch's log writer keeps the last
  4 MiB of redacted output in its own memory. The management engine-log read
  and the reason Keystone gives for a failed launch are served from that
  buffer. The buffer lasts until 60 seconds after the engine exits, then it
  is gone. A host restart also loses it; a role restart does not, because the
  writer runs beside the engine.

Set it in the document, with `--set engine_logs=memory` on `keystone start host`
(`--set host.engine_logs=memory` on `keystone start standalone`), or with
`KEYSTONE_SET__ENGINE_LOGS=memory` (`KEYSTONE_SET__HOST__ENGINE_LOGS` for
standalone). Any other value refuses the start. It applies to launches from
the next start. `--debug-engine-logs` is refused together with `memory`,
because raw log files would defeat it. Redaction removes credentials, not
prompts or outputs; see [data retention](data-retention.md) for everything
Keystone keeps.

### LMCache and zero retention

`lmcache` decides whether deployments on the machine may use LMCache, a
private KV cache server per model instance in host RAM
([LMCache](../guide/engines.md#lmcache)):

- `auto` (the default): every deployment that can use it does, unless it
  says `lmcache: off`.
- `off`: no deployment on the machine uses it (status shows "LMCache off:
  turned off on this host", reason `host_off`), and a deployment with
  `lmcache: required` is refused there, `lmcache_unavailable:host_off`. A
  role that starts with `off` and finds LMCache servers it started before
  drains each instance using one, stops it with its server and starts it
  again without LMCache; a parked one is released like an idle stop.

`retention` is `standard` (the default) or `zero`
([zero data retention](data-retention.md#zero-data-retention)). With `zero`
the machine keeps engine logs in memory as `engine_logs: memory` does (a
document that also states `engine_logs: files` refuses the start, and
`--debug-engine-logs` is refused), starts engine and LMCache processes with
no core dumps, and never starts LMCache (`lmcache: required` is refused
`retention_zero:lmcache`); servers already running are stopped as for
`lmcache: off`.

Set them in the document, with `--set lmcache=off` or `--set retention=zero`
on `keystone start host` (`--set host.lmcache=off`, `--set host.retention=zero`
on `keystone start standalone`), or with `KEYSTONE_SET__LMCACHE=off` and
`KEYSTONE_SET__RETENTION=zero` (`KEYSTONE_SET__HOST__LMCACHE`,
`KEYSTONE_SET__HOST__RETENTION` for standalone). Any other value refuses the
start. A host publishes both with its document, so placement refuses a
`required` deployment there before anything is sent; a change takes a restart.
After the restart every start on the machine, the instances started again
after their servers were stopped included, follows the settings the role now
runs under, whatever they were when a deployment was made, and `keystone
engine list` shows LMCache off with the reason under them.

Apart from these settings, decision deployments (`api: decisions`) on SGLang,
and SGLang deployments that state `--disable-radix-cache`, run without
LMCache (`engine_unsupported`;
[sgl-project/sglang#45929](https://github.com/sgl-project/sglang/issues/45929)),
and embedding deployments (`api: embeddings`) run without it on every engine
(`embeddings_unsupported`). `lmcache: required` is refused for all of them
([LMCache](../guide/engines.md#lmcache)).

### Engine usage reporting

`engine_telemetry` says whether the engines a host starts may report their own
use off the machine. By default they do not.

- `off` (the default) starts every engine with its opt-outs set:
  `DO_NOT_TRACK=1` for every engine, and for vLLM also `VLLM_DO_NOT_TRACK=1`
  and `VLLM_NO_USAGE_STATS=1`. vLLM otherwise posts the platform, the model
  architecture and the engine settings to `stats.vllm.ai` when it starts, and
  a short report every ten minutes after. SGLang, llama.cpp and TensorFold report nothing of
  their own use; `DO_NOT_TRACK=1` turns off the Hugging Face Hub library's
  telemetry in the Python engines, and a custom engine may honour it.
- `allow` sets none of them, so each engine keeps its own default (vLLM then
  reports as above). LMCache, when it runs, still starts with its own
  reporting off (`LMCACHE_TRACK_USAGE=false`) in the server and the engine.

Neither a profile nor a deployment can set these names
(`engine_env_reserved:<name>`). TensorFold's release check, which asks GitHub
for a newer version, is off on every launch whatever this says.

Set it in the document, with `--set engine_telemetry=allow` on `keystone start
host` (`--set host.engine_telemetry=allow` on `keystone start standalone`), or
with `KEYSTONE_SET__ENGINE_TELEMETRY=allow`
(`KEYSTONE_SET__HOST__ENGINE_TELEMETRY` for standalone). Any other value
refuses the start. It applies to launches from the next start; an engine
already running keeps the environment it started with. See
[data retention](data-retention.md#nothing-reported-off-the-host).

### Tracing

Keystone can take part in a distributed trace: it reads a caller's W3C
`traceparent` and `tracestate`, records its own spans for each request (wait,
wake, dispatch, the forward to the engine) and exports them over OTLP/HTTP
with protobuf encoding to a collector you name. It is off until a role's
document names an endpoint. Off, Keystone reads no trace header, builds no
exporter, opens no connection and sends no trace header to a host or an
engine. What a caller sends and gets: [Trace context](../guide/requests.md#trace-context).
What the spans hold: [Traces](data-retention.md#traces).

A server document (standalone: under `server:`, covering the whole process,
router and embedded host):

```yaml
observability:
  tracing:
    endpoint: https://collector.example.internal:4318/v1/traces
    headers_file: /etc/keystone/otlp-headers   # optional
    sample_ratio: 1.0                         # 0.0 to 1.0
    caller_context: parent                    # parent | link | ignore
```

A host document:

```yaml
observability:
  tracing:
    endpoint: http://127.0.0.1:4318/v1/traces
    headers_file: /etc/keystone/otlp-headers   # optional
    engines: off                              # off | on
```

| Field | Roles | Default | Meaning |
|---|---|---|---|
| `endpoint` | server, host | none: tracing off | The collector's OTLP/HTTP traces URL, used exactly as written (include the path, usually `/v1/traces`). An `http://` or `https://` URL naming a host, with no user or password in it. On a host, without it the host records no spans and passes the router's trace context on unchanged. |
| `headers_file` | server, host | none | Headers the collector needs, such as an API key. An absolute path; refused without `endpoint`. |
| `sample_ratio` | server | `1.0` | The share of new traces recorded, from `0.0` to `1.0`. A request that arrives with a caller's context follows the caller's sampled flag instead. An unsampled request records nothing, but still passes its context on with the sampled flag clear. Activation traces (a cold start, a wake, a switch) are recorded at every ratio. |
| `caller_context` | server | `parent` | What the router does with a caller's valid `traceparent`: `parent` puts Keystone's request span in the caller's trace; `link` starts a new trace whose request span links to the caller's; `ignore` reads neither header. |
| `engines` | host (standalone: `host.observability.tracing.engines`) | `off` | `on` lets vLLM 0.31.0 or newer and SGLang 0.5.22 or newer export their own spans to the host's endpoint ([Engine tracing](../guide/engines.md#engine-tracing)). |

**Standalone.** `server.observability.tracing` takes `endpoint`,
`headers_file`, `sample_ratio` and `caller_context` and covers the router and
the embedded host. `host.observability.tracing` takes only `engines`; any
other field there refuses the start. The engines export to the server block's
endpoint, so `engines: on` needs that endpoint on loopback.

**The headers file.** One `Name: value` header per line; blank lines and lines
starting with `#` are skipped:

```text
# Collector credentials
Authorization: Bearer 0123456789abcdef
X-Scope-OrgID: lab
```

It must be a regular file (not a symbolic link) owned by the user Keystone
runs as, with no group or other permissions (`chmod 600`), and at most 64 KiB.
A file that breaks these rules, a line that is not `Name: value`, a name that
is not a valid HTTP header name, an empty value or a control character in a
value refuses the start. The message names the path and the line number,
never the line's text. The values are never logged and never shown by
`config show` or status, which show the path only. The file is read once,
when the role starts.

**Refused at start.** A field the block does not take; an `endpoint` that is
not an `http` or `https` URL naming a host, or carries a user or password
(credentials go in `headers_file`); a relative `headers_file`, or one without
an `endpoint`; a `sample_ratio` that is not a number from 0.0 to 1.0; a
`caller_context` other than `parent`, `link` or `ignore`; an `engines` other
than `off` or `on`; and `engines: on` unless the endpoint is on loopback
(`localhost`, `127.0.0.0/8` or `::1`): engines export without TLS, and their
spans stay on the machine. An `http://` endpoint that is not on loopback is
accepted with a warning at start:

```text
warning: tracing exports over plain HTTP to http://collector.lan:4318/v1/traces (not loopback); spans travel unencrypted
```

**Environment.** Keystone ignores `OTEL_*` variables in its own environment.
Tracing never turns on, or goes to another collector, because a unit file
carries one; the settings here are the only way in.

**Export.** Spans wait in a queue in memory of at most 2048 spans and are
sent every 5 seconds, at most 512 per request. When the queue is full, new
spans are dropped and counted. An export that cannot reach the collector, or
gets a retryable answer, is tried up to three more times, backing off; then the batch
is dropped and counted. None of this delays or changes a request, a readiness check
or a lifecycle step. A role log notice reports dropped spans and export
failures at most once a minute. A stopping role sends what is queued for at
most 2 seconds.

**Status.** `keystone status deployment <name>` shows the role's `tracing: off`, or
`tracing: on → <endpoint>, spans dropped <n>` with the last export error
since the start; `keystone list hosts` shows the same line for each host, from
its latest report. Each instance shows `engine tracing: on` or
`engine tracing: off (<reason>)`. The JSON output carries the same fields
(`tracing`, and `engine_tracing` per instance).

Every field is settable by path, like any setting: `--set
observability.tracing.endpoint=http://127.0.0.1:4318/v1/traces` on `keystone
start server` or `keystone start host`, or
`KEYSTONE_SET__OBSERVABILITY__TRACING__ENDPOINT=...`; standalone with the
`server.` or `host.` prefix (`--set host.observability.tracing.engines=on`,
`KEYSTONE_SET__SERVER__OBSERVABILITY__TRACING__SAMPLE_RATIO=0.1`). The settings
belong to the role: no deployment or profile field changes them, and a change
takes a restart.

## Any setting by its path

Every setting in a server, host or standalone document can be changed without
editing the file:

- on the command line, with `--set <path>=<value>` (repeatable) on
  `keystone start server`, `keystone start host`, `keystone start standalone`,
  `keystone validate config` and `keystone config show`;
- in the environment, with `KEYSTONE_SET__<PATH>=<value>`, where a double
  underscore separates the keys of the path. Keys match the document's field
  names in any case, so `KEYSTONE_SET__SHUTDOWN__DRAIN_TIMEOUT=45s` sets
  `shutdown.drain_timeout`. A name inside a map (a listener, a runtime
  profile, a label) is read in lower case from a variable.

The path is the field's place in the document, in the document's own shape:
a standalone document's host settings are under `host.` and its server
settings under `server.`.

```bash
# A longer shutdown drain for this run of a server.
keystone start server --set shutdown.drain_timeout=90s

# A host that reports its engine load every 2 seconds, from its unit file.
KEYSTONE_SET__LOAD_REPORT_INTERVAL=2s

# A host where no request waits: one beyond a model's running-request bound, or
# for a model not loaded, is refused 429 at once (see the parking guide).
keystone start host --set resource_policy.queue.max_pending_per_deployment=0

# Standalone: the switch drain bound and the response timing header.
keystone start standalone --set server.switching.drain_timeout=45s \
  --set server.observability.timing_header=true

# Standalone: a longer silence bound between a reply's outputs, from the environment.
KEYSTONE_SET__HOST__RESOURCE_POLICY__QUEUE__STREAM_IDLE_TIMEOUT=600s
```

The same standalone setting in its document:

```yaml
host:
  resource_policy:
    queue:
      stream_idle_timeout: "600s"
```

### Standalone memory limits

Standalone admits deployments against limits it derives from the memory it
observes at start: a managed limit of 50 % and a free reserve of 20 % (on a
discrete-GPU machine, of host RAM; each card's limits are derived from the card
and are not settable). To admit a larger model, raise the managed limit with a
size or a whole percentage:

```bash
keystone start standalone --set host.resource_policy.memory.system.managed_limit=90GiB
KEYSTONE_SET__HOST__RESOURCE_POLICY__MEMORY__SYSTEM__MANAGED_LIMIT=75%
```

```yaml
host:
  resource_policy:
    memory:
      system:
        managed_limit: "90GiB"   # or "75%"; auto is 50 %
        free_reserve: auto       # auto is 20 %
```

The managed limit and the free reserve must fit the memory together; a start
whose limits do not is refused with both numbers. Every start applies the limits
in force to the stored policy, and `auto` returns to the default. A limit lowered
below what running models already hold is refused until they stop. A higher limit
leaves less memory for everything else on the machine.

Fitting the total is not the whole check. A deployment starts only when the
memory available at that moment (`MemAvailable`, not `MemTotal`) covers its
startup charge plus the free reserve. On a 121.7 GiB machine, a 110 GiB managed
limit and an 11 GiB free reserve are accepted, but with 118 GiB available a
deployment that needs 109 GiB at startup is refused: 118 − 109 leaves 9 GiB,
less than the 11 GiB reserve. The refusal gives the figures, and
`keystone start deployment --wait` exits with `insufficient_resources`:

```text
insufficient_memory: needs 109.0 GiB of system memory, 118.0 GiB available and a 11.0 GiB free reserve to keep, 2.0 GiB short
```

The deployment waits for memory, so free some (stop or park another deployment,
or close other programs) or lower the managed limit or the free reserve. When the
role starts, or a host connects, and its managed limit plus free reserve is more
than the memory available then (beyond what running deployments already hold),
the log and `keystone list hosts` show a warning with the figures: a deployment
near the limit will not start until that much memory is freed. It is a warning;
the start goes ahead.

How a value is read and checked:

- A value is read exactly as the same text in the YAML document would be:
  `true` and `false` are booleans, `30` is a number, `30s` and `16GiB` are
  text; a list is written in YAML's bracket form, `[--enforce-eager, --max-num-seqs, 4]`.
  The document is then checked exactly as if the file said it, so a duration
  written as `30` or a timeout outside its range is refused, naming the
  override that stated it.
- A path that does not exist is refused, with the valid paths nearest to it.
  A path that names a block (such as `shutdown`) is refused with the settings
  inside it.
- `--set` wins over `KEYSTONE_SET__…` for the same setting; both win over the
  document.
- A setting that also has a named flag or variable (the tables above) can be
  stated both ways only if the two agree: `--deep-park on` together with
  `--set local_engine.deep_park=off` (or `KEYSTONE_DEEP_PARK=on` with
  `KEYSTONE_SET__LOCAL_ENGINE__DEEP_PARK=off`) refuses the start and names both.
- Secrets are never command-line values. `--set` is refused for a setting
  that names a key, a token or a credential (for example
  `model_sources.huggingface_token_file`, a profile's `credential_ref`, or a
  profile's engine `env`); state it in the document or with `KEYSTONE_SET__…`.
- A host applies its overrides again when `keystone engine add` or `remove`
  reloads its document, so a live reload compares the file plus the same
  overrides with what the host runs.

### Standalone parked limit

Parked models keep part of their memory: their parked footprint. Standalone
lets parked models hold at most a quarter of the memory it observes (on a
discrete-GPU machine, of host RAM). A park whose footprint would exceed it is
refused (`parked_capacity`) and the model stays loaded; a parked
Qwen3.8-27B with a DFlash2 drafter measured 33.4 GiB, above the quarter of a
128 GB machine. With LMCache on, the LMCache server's pool and overhead stay
charged while the model is parked and count toward its parked footprint. The
refusal's reason names the limit and the value that holds the park, for
example on a machine with 64 GiB of RAM: `host local needs 24.5 GiB of system
memory parked, above its whole 15.3 GiB parked limit (raise
host.resource_policy.memory.system.parked_limit to at least 25078MiB)`.
Raise the parked limit with a size or a whole percentage:

```bash
keystone start standalone --set host.resource_policy.memory.system.parked_limit=40GiB
KEYSTONE_SET__HOST__RESOURCE_POLICY__MEMORY__SYSTEM__PARKED_LIMIT=35%
```

```yaml
host:
  resource_policy:
    memory:
      system:
        parked_limit: "40GiB"    # or "35%"; auto is 25 %
```

`--set` wins over the variable, and both over the document. The parked limit
is part of the managed memory, so it may not exceed the managed limit: a start
whose parked limit does is refused with both numbers (raise the managed limit
too). `0B` parks nothing. A document that leaves it out or says `auto` keeps the
derived quarter, and its stored policy is unchanged. A card's own parked limit
(the CUDA contexts parked engines leave on it) stays derived. A host role states
its limits literally, in `resource_policy.domains.<domain>.parked_limit`, and
takes `--set` and `KEYSTONE_SET__…` the same way.

### Standalone host-KV limit

KV cache kept in host RAM outside the engine counts against the host-KV
limit; on standalone that is the [LMCache](../guide/engines.md#lmcache) pool
of each model that uses it. Standalone sets the limit at a tenth of the memory
it observes at each start (on a discrete-GPU machine, of host RAM), so it
differs per machine and follows the machine, not the memory in use: 12.17 GiB
on a 128 GB GB10, about 6.1 GiB on a laptop with 61 GiB of RAM. A model's
automatic pool (`lmcache_pool: auto`, the default) is sized to one full
context of the model and never exceeds this limit less the model's own host
KV; when the pools of the models already running leave less room, it shrinks
to the room left with a warning, and with less than 1 GiB left the model runs
without LMCache (`host_kv_room`). A stated `lmcache_pool` is not shrunk: a
model is not admitted while it, with the pools already running, would exceed
the limit, so on that machine no stated `lmcache_pool` above 12 GiB fits.
Such a start exits 4 (`insufficient_resources`) with a message that names
the limit and this setting:
`host_kv (needs 20.0 GiB, limit 12.2 GiB; raise host.resource_policy.memory.system.host_kv_limit or lower lmcache_pool)`
(on a host role, it names that host's
`resource_policy.domains.<domain>.host_kv_limit`). Raise the limit with a
size or a whole percentage (as with the other limits, a percentage is of the
memory observed at start):

```bash
keystone start standalone --set host.resource_policy.memory.system.host_kv_limit=24GiB
KEYSTONE_SET__HOST__RESOURCE_POLICY__MEMORY__SYSTEM__HOST_KV_LIMIT=20%
```

```yaml
host:
  resource_policy:
    memory:
      system:
        host_kv_limit: "24GiB"   # or "20%"; auto is 10 %
```

`--set` wins over the variable, and both over the document. It takes what a
host role's `resource_policy.domains.<domain>.host_kv_limit` takes, any size
from `0B` (no pool fits), and is kept as stated, even above the managed limit;
the pool is also part of the managed memory, so the managed limit still
bounds it. A document that leaves it out or says `auto` keeps the derived
tenth, and its stored policy is unchanged. It applies to host memory only; a
card's domain has no host-KV limit. The
[LMCache section](../guide/engines.md#lmcache) of the engines guide has a
long-prompt example that sets both.

### Parked growth limit

Some engines leave memory behind on every park and wake: vLLM 0.30 on a GB10
held a parked charge of 4.7 GiB after its first park, 9.6 GiB after the
second and 13.4 GiB after the third, while its GPU memory returned to the same
22.1 GiB on every wake. Keystone measures every park, so it charges what the
engine holds, but the engine holds more each cycle. A fresh start gives that
memory back.

So once a launch's parked charge has grown past a bound since its first
measured park, its next park is a stop instead: an idle park, a switch that
releases it, and `keystone park` alike. The stop is an ordinary one, so the
next request starts the model fresh; `keystone status` prints a `Parked` line
(`its next park stops it (parked_growth)`, then `stopped instead of parked`),
and the JSON status lists the numbers under `parked.growth`.

The bound is host policy, `resource_policy.parked_growth_limit`:

- `auto` (the default): the first parked charge again, so a launch may double
  it;
- a whole percentage of the first parked charge, `0%` to `10000%`;
- a size of growth, such as `8GiB`;
- `off`: never stop for growth.

```bash
# A host role.
keystone start host --set resource_policy.parked_growth_limit=50%
KEYSTONE_SET__RESOURCE_POLICY__PARKED_GROWTH_LIMIT=8GiB

# Standalone.
keystone start standalone --set host.resource_policy.parked_growth_limit=off
KEYSTONE_SET__HOST__RESOURCE_POLICY__PARKED_GROWTH_LIMIT=200%
```

```yaml
host:
  resource_policy:
    parked_growth_limit: auto   # or "50%", "8GiB", off
```

A host document states it as `resource_policy.parked_growth_limit`. `--set`
wins over the variable, and both over the document. A document that leaves it
out or says `auto` keeps the default, and its published and stored policy is
unchanged.

## Seeing the effective configuration

`keystone config show` prints the value each setting of a role will have, and
where it came from: `default`, `yaml`, `env` (a named variable or
`KEYSTONE_SET__…`), `flag` or `set`. It reads the document named by `--config` (or
`KEYSTONE_CONFIG`), whose `kind` is the role; without one it reads the document
of the role on this machine (`--role server|host|standalone` chooses; with no
role there yet, standalone's), which may not exist yet. It applies `--set` and the environment
as the start would, checks the result the same way, and writes nothing.

```text
$ keystone config show --set server.switching.drain_timeout=45s
standalone (document /home/me/.local/state/keystone/config/standalone.yaml)
SETTING                                            VALUE                               SOURCE
host.connection                                    embedded                            yaml
host.local_engine.deep_park                        on                                  default
host.local_engine.installation_drift               warn                                default
host.local_engine.trust_remote_code                false                               default
host.model_sources.http                            allowed                             default
host.model_sources.huggingface                     allowed                             default
host.model_sources.huggingface_endpoint            https://huggingface.co              default
host.model_sources.max_bytes                       500GiB                              default
host.model_sources.plain_http                      denied                              default
host.model_store.path                              /home/me/models                     default
host.name                                          local                               yaml
host.resource_policy.allowed_devices               auto                                yaml
host.resource_policy.endpoint_port_range.end       8199                                default
host.resource_policy.endpoint_port_range.start     8100                                default
host.resource_policy.memory.accounting             auto                                yaml
host.resource_policy.memory.system.free_reserve    auto                                yaml
host.resource_policy.memory.system.host_kv_limit   auto                                yaml
host.resource_policy.memory.system.managed_limit   auto                                yaml
host.resource_policy.memory.system.parked_limit    auto                                yaml
host.resource_policy.parked_growth_limit           auto                                yaml
host.state_dir                                     /home/me/.local/state/keystone/host     yaml
name                                               local                               yaml
server.groups.stall_timeout                        120s                                default
server.listeners.inference.authentication          api_key                             yaml
server.listeners.inference.bind                    0.0.0.0:8443                        yaml
server.listeners.management.authentication         admin_token                         yaml
server.listeners.management.bind                   127.0.0.1:7443                      yaml
server.name                                        local                               yaml
server.observability.timing_header                 false                               default
server.state_dir                                   /home/me/.local/state/keystone/server   yaml
server.switching.drain_timeout                     45s                                 set
shutdown.drain_timeout                             30s                                 default
state_dir                                          /home/me/.local/state/keystone          default
```

`--format json` (or `--json`) prints the JSON result instead:
`{"role", "document", "settings": [{"path", "value", "source"}]}`. The flags a
role start takes (`--deep-park`, `--listen`, ...) are not options of `config
show`; their variables are read from the environment, and `--set` stands in
for them.

`config show` does not ask a running role. It shows what a start with the
same document, the same environment and the same `--set` options would use,
so a role started with `--set`, a named flag or a unit's `.env` file shows
those values only when `config show` is given the same `--set` options or
variables.

## Command options that are not settings

`--format text|json` (`--json`), `--output`, `--request-id`, `--wait`,
`--activate`, `--evict`, `--initialize-timeout`, `validate config --host` and
the other per-command options change one command's behaviour, not the role's
configuration, so they have no variable or YAML form. `--debug-engine-logs` on
`start host` and `start standalone` is a flag only on purpose: full engine logs
are written without redaction and may contain secrets, so a variable left in a
shell or unit file must not turn them on. The engine log's redaction, rotation
(16 MiB, two older files), the in-memory buffer of `engine_logs: memory`
(4 MiB) and the management tail bound (256 KiB) are fixed, not settings
([engine logs](install.md#engine-logs-and-troubleshooting)).

Commands print text (tables, or a summary with details) unless `--format json`
is given, even when their output is piped. `start server`, `start host` and
`start standalone` print text when their output is a terminal and one JSON
object per line otherwise, so the journal and log files are JSON; `--format`
overrides that either way.

## Offline model loading

Keystone fetches and verifies model files itself and gives every engine a local
path, so every engine Keystone launches starts with its model-hub offline
switches enabled. Both `HF_HUB_OFFLINE` and `TRANSFORMERS_OFFLINE` are reserved
for Keystone: `engine add --env` and deployment `engine_config.env` cannot
override them.

| Engine | Launch behavior |
|---|---|
| vLLM, SGLang, TensorFold 0.6 (Python) and custom engines | Both `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` are always set. |
| TensorFold native | `HF_HUB_OFFLINE=1`; no Transformers switch. |
| llama.cpp | The engine uses its own `--offline` option. |

These are library settings, not a network sandbox. The local source must
already contain all files the model needs, including its tokenizer and any
processor or template. Setting a switch cannot supply a missing file.

### What a vLLM or SGLang source must hold

Before it accepts a vLLM or SGLang launch, the host checks the model's
directory and refuses the launch by name when a file the engine cannot start
without is missing. Nothing is started, and `keystone start` and
`keystone status deployment <name>` show the code with what to add. The usual
cause is a `model.source.huggingface.files` list that leaves the file out.

| Refusal | The model directory must hold at least one of |
|---|---|
| `source_incomplete:config` | `config.json`, or `params.json` (Mistral-format checkpoints) |
| `source_incomplete:tokenizer` | `tokenizer.json`, `tokenizer.model`, `tokenizer.model.v3`, `tekken.json`, `spiece.model`, `sentencepiece.bpe.model`, `vocab.json`, `vocab.txt`, `tiktoken.model`, `qwen.tiktoken` |
| `source_incomplete:draft_config` | In the draft model's directory: `config.json` or `params.json` |

- The files are looked for at the top of the directory, as regular files.
  `tokenizer_config.json` alone does not count: it holds no vocabulary.
- A draft model needs a config file and no tokenizer.
- On vLLM, a `--tokenizer` argument (the engine's own or the deployment's)
  skips the tokenizer requirement and `--hf-config-path` skips the config
  requirement: the engine reads them from where the argument points. When the
  argument names an absolute path on the host, that path is checked instead:
  it must exist and, if it is a directory, hold the file. A missing path or a
  directory without the file is refused with the same code. Any other value
  (a name the engine resolves itself) is not checked.
- Only a model path that is a directory on the host is checked. Templates and
  processor files are not checked; other engines are not checked.
- The checkpoint digest covers every file in the directory, so after adding a
  file, deploy the model again so its files are measured again, then start it.
- The codes travel between a host and a server that both have this check. A
  host connected to an older server still refuses the launch at once, and the
  server shows `unauthorized`; the host's role log names the missing part. An
  older host does not check, and the engine fails as it starts.

## Variables Keystone sets for engines

Keystone starts each engine with a closed environment. `KEYSTONE_ENGINE_LOG`,
`KEYSTONE_EXTRA_APPROVALS`, `KEYSTONE_RENDEZVOUS_DIR`, `KEYSTONE_OBSERVATION_DIR`,
`KEYSTONE_VLLM_ADMIN_KEY`, `KEYSTONE_ENGINE_API_KEY` and `KEYSTONE_DEBUG_ENGINE_LOGS` are
written by Keystone for the engine process; setting them yourself has no effect.
For TensorFold 0.6 it also writes `TENSORFOLD_NO_UPDATE_CHECK`, `HF_HUB_OFFLINE`,
`TRANSFORMERS_OFFLINE` and `TORCH_EXTENSIONS_DIR`
(`<state dir>/engines/tensorfold/<version>/torch_extensions`, private to the
service user); for TensorFold native, `TENSORFOLD_NO_UPDATE_CHECK`,
`HF_HUB_OFFLINE`, `TENSORFOLD_CUDA_MEMORY_LIMIT_GB` (the declared allocation)
and `TENSORFOLD_MEMORY_RESERVE_GIB=2`, and its PATH is the system's alone.
Under `engine_telemetry: off` (the default) it writes
`DO_NOT_TRACK=1` for every engine and `VLLM_DO_NOT_TRACK=1` and
`VLLM_NO_USAGE_STATS=1` for vLLM ([Engine usage reporting](#engine-usage-reporting)).
On a launch with engine tracing ([Tracing](#tracing)) it writes
`OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf` for vLLM and SGLang,
`OTEL_SERVICE_NAME=vllm` and `OTEL_RESOURCE_ATTRIBUTES` (the deployment and
instance) for vLLM, and `SGLANG_TRACE_LEVEL=1` for SGLang.
Engines do not inherit the role's environment wholesale. Every built-in and
custom engine starts with its offline switches pinned
([Offline model loading](#offline-model-loading)). The CUDA toolkit is also
available through a profile's `cuda_home`: whether set for the role's own
installation, detected by `keystone engine add`, or written in `runtime_profiles`,
it puts `<cuda_home>/bin` on the engine's PATH and sets its `CUDA_HOME`.

The installer has its own options; see [Install](install.md#installing-with-installsh).
