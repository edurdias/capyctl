<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/logo-dark.png">
    <img src="docs/brand/logo-light.png" alt="CapyCTL" width="420">
  </picture>
</p>

# CapyCTL

Control what runs next.

Run your models on your own GPUs. Deploy, park, wake and switch models on vLLM
and SGLang, behind one OpenAI-compatible endpoint, even when they don't all fit
at once.

Most GPU machines can hold one or two models at a time. CapyCTL runs your
inference engines for you, parks the models nobody is using so their GPU
memory is released, and wakes or switches to the one a request asks for. It
puts one OpenAI-compatible endpoint in front of every machine you enroll, and
it decides where each model runs while tracking the memory it hands out.
Engines listen on loopback only; hosts talk to the server over gRPC with
mutual TLS. [How it works](docs/guide/how-it-works.md) has a picture.

## Status

The [published guides](https://edurdias.github.io/capyctl/docs/) match the
[latest release](https://github.com/edurdias/capyctl/releases/latest).
`main` also includes work for the next release. Live qualification of the
core 0.2 features and fixes is still pending. CPU and Fake-engine tests are not
qualification. Expect breaking changes between minor versions.

Capabilities in the latest release (CPU and Fake-engine tests are not qualification):

- vLLM, SGLang, TensorFold and llama.cpp engines, one GPU per model, on unified-memory
  machines and on discrete NVIDIA cards, where CapyCTL counts the card's memory apart from
  host RAM and picks the GPU on a machine with several.
- Any other inference server as a
  [custom engine](docs/guide/engines.md#custom-engines), started from a manifest
  you write (one machine, restart only).
- One machine (standalone) or a server with several GPU hosts.
- One model across two machines (`tensor_parallel: 2` over a direct link) with vLLM,
  SGLang and TensorFold (restart only).
- One model across identical GPUs of one machine with vLLM, SGLang or llama.cpp,
  with automatic GPU-count selection and per-card memory accounting. Qualified
  on two RTX A6000 cards; vLLM and SGLang also park and wake across both cards
  ([several GPUs](docs/guide/deploy.md#one-model-on-several-gpus)).
- Parking, waking and switching models under a memory budget; on a discrete
  card, parking into host RAM.
- An OpenAI-compatible API (`/v1/models`, `/v1/chat/completions`), with
  streaming and tool calls, on the network with an API key.
- Decision models (`api: decisions`) on llama.cpp and SGLang, answering
  `POST /v1/systemone` with probabilities (one machine, restart only).
- A request ID on every answer, with your own `X-Request-Id` echoed back, and
  timing and token metrics on decision answers
  ([request IDs and metrics](docs/guide/requests.md#request-ids-and-metrics)).
- Engine logs kept in memory only, so no prompt or answer reaches the disk
  ([data retention](docs/operations/data-retention.md)).
- A management API a program can drive: create, start, watch and retry
  ([driving CapyCTL from a controller](docs/guide/controller.md)).
- A host or standalone role inside a container
  ([running in a container](docs/operations/install.md#running-in-a-container));
  run so far with Docker on a unified-memory machine and on a discrete GPU.
- A web UI for managing deployments, engines and hosts, with a model playground
  ([the web UI](docs/guide/web-ui.md)); embeddings, typed extraction, optional
  tracing, LMCache sleep support and fixed memory shares. Native qualification
  of the new capabilities remains pending; CPU and Fake-engine tests are not
  qualification.
- New in 0.3.0: engine installation as confirmed, tracked jobs
  ([prepare an engine](docs/guide/engines.md#prepare-an-engine)), up to 16
  [named inference keys](docs/operations/network-access.md#named-keys), local
  [desktop permissions](docs/guide/desktop.md), and set-up commands for the
  Pi, omp and OpenCode coding agents
  ([configure a coding agent](docs/guide/harnesses.md)).
- Linux on x86-64 and ARM64, NVIDIA GPUs. From 0.3.0 on, the release binaries
  link glibc dynamically and are built on Ubuntu 22.04 for glibc 2.35 or newer
  (Ubuntu 22.04, Debian 12, Ubuntu 24.04 and Debian 13 are supported; musl
  systems such as Alpine cannot run them). Earlier 0.2.x archives were built
  for glibc 2.39 or newer. The installer checks; see
  [Requirements](docs/guide/install.md#requirements).

Not there yet:

- Groups of three or more machines, and single-host models on more than two GPUs,
  are not qualified yet.
- Other GPU vendors and operating systems are not supported.
- Parking relies on engine development controls. CapyCTL keeps them on loopback
  behind a per-launch key, but they are not production-hardened; a host can
  opt out (`--deep-park off`, see the
  [settings reference](docs/operations/configuration.md#engine-installation)).

CapyCTL 0.3.0 adds separately confirmed user-local engine preparation.
You can also bring your own vLLM, SGLang or TensorFold environment, llama.cpp build
or other server. CapyCTL never installs GPU drivers, CUDA or system packages.
Models come from a directory or from Hugging Face.

## Install

A release is one self-contained binary per architecture (Linux x86-64 and
ARM64). Install the latest release:

```bash
curl -fsSL https://edurdias.github.io/capyctl/install.sh | sh
capyctl --version
```

The installer checks every download against the release's `SHA256SUMS` and
refuses on a mismatch. See the [release install guide](https://edurdias.github.io/capyctl/docs/install/)
to install a particular version and [`docs/operations/install.md`](docs/operations/install.md)
for services, upgrades and rollback. Building from source needs stable Rust
and `protoc` (`sudo apt install protobuf-compiler`), on ARM64 too:
`cargo build --release --locked -p capyctl-cli`.

## Quickstart: one machine

Standalone runs the server and one host in a single process. Register the
engine you have, then start:

```bash
capyctl engine add ~/venvs/vllm   # a vLLM, SGLang or TensorFold environment
capyctl start standalone          # inference on 0.0.0.0:8443, API key required
```

```text
capyctl 0.3.1 standalone ready

  Inference     0.0.0.0:8443 (API key required)
  Management    127.0.0.1:7443
  Engines       vllm
  State         /home/me/.local/state/capyctl
  Credentials   /home/me/.local/state/capyctl/identity/credentials
```

The first start writes its configuration and an API key under
`~/.local/state/capyctl`, and reads the GPU. Models live in `~/models`. Every
setting can be given in the YAML document, as a flag or as an environment
variable (a flag wins over a variable, which wins over the document);
`--set path=value` changes any setting for one run, and `capyctl config show`
prints each value and where it came from
([`docs/operations/configuration.md`](docs/operations/configuration.md)).

In another shell, write a deployment. Three fields are enough:

```yaml
name: my-model
engine: vllm                 # or sglang, or a name from `capyctl engine list`
model: Qwen3-4B              # a directory under ~/models, an absolute path,
                             # or {hf: Qwen/Qwen3-4B-Instruct-2507}
```

CapyCTL fills in the rest: the route is the name, the engine's memory is sized
from the checkpoint and the GPU, the GPU is picked, and the park tier follows
the hardware. A Hugging Face repository is pinned to the commit it names when
you deploy, then downloaded into `~/models/sources` (500 GiB cap for all
downloads). Every other field of
[`docs/examples/deployment-single.yaml`](docs/examples/deployment-single.yaml)
may be added to override a default.

```bash
capyctl deploy model --file my-model.yaml --activate --wait
capyctl list deployments
```

```text
Request identity: 01M3R78B47ANFBFVFY40HATPYJ (reuse --request-id 01M3R78B47ANFBFVFY40HATPYJ to recover this command)
Waiting for the checkpoint digest of my-model to be measured (at most 900s)
Deployed my-model: ready

  Revision    1
  Hosts       gpu-box
  Ready       1/1
  Startup     28.5 GiB
  Context     26752 tokens
  Operation   initialize succeeded

NAME       STATE   READY   REVISION   HOSTS
my-model   ready   1/1     1          gpu-box
```

Commands print text: a table for `list`, `status`, `engine list`,
`engine detect` and `config show`, and a short summary for commands that change
something. On a terminal, `capyctl start` prints text too. For scripts,
`--json` (or `--format json`) prints the full JSON result instead, and makes
errors JSON too; a role's output is JSON whenever it is not a terminal.

Send a request with the API key:

```bash
KEY=$(sed -n 's/^api_key: //p' ~/.local/state/capyctl/identity/credentials)
curl http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "my-model", "messages": [{"role": "user", "content": "Hello"}]}'
```

From another machine, use this machine's name or Tailscale address instead
of `127.0.0.1`. To keep inference on this machine only, start with
`--listen 127.0.0.1:8443`; to narrow it to a tailnet or put it behind a TLS
proxy, see [`docs/operations/network-access.md`](docs/operations/network-access.md).

`capyctl park deployment my-model` frees its GPU memory and the next request
wakes it; `capyctl stop deployment my-model` stops it;
`capyctl delete deployment my-model --stop` removes it.

## Several machines

One machine runs the server; each GPU machine runs a host. The outline below
uses `gpu-box` as the host name. The full setup, including system services
and file locations, is in
[`docs/operations/install.md`](docs/operations/install.md).

On the server machine:

```bash
capyctl init server --output server.yaml
# edit server.yaml: listeners and enrollment addresses (docs/examples/server.yaml)
capyctl validate config --file server.yaml
capyctl start server --config server.yaml
capyctl invite host gpu-box --output gpu-box.join
```

Copy `gpu-box.join` to the GPU machine (`scp -p` keeps its 0600 mode), then:

```bash
capyctl init host --output host.yaml
# host.yaml validates as written (limits derived from this machine, models
# in ~/models); edit its name and ingress (docs/examples/host.yaml)
capyctl validate config --file host.yaml
capyctl join host --join-file gpu-box.join --config host.yaml
capyctl start host --config host.yaml
capyctl engine add ~/venvs/vllm   # in another shell
```

Back on the server machine, deploy through the server. A command run on a
machine uses the role running there, with no `--config`: on the server machine
the server, on a standalone machine the standalone role. On a host machine the
host's own commands (`capyctl engine`, `capyctl config show`) use the host, and a
command that needs the server says to run it on the server (see
[`docs/operations/configuration.md`](docs/operations/configuration.md#which-role-a-command-uses)).

```bash
capyctl list hosts
capyctl deploy model --file deployment.yaml --activate --wait
capyctl list deployments
capyctl park deployment <name>
```

```text
$ capyctl list hosts
NAME      STATE    ELIGIBLE   VERSION   COMPATIBILITY   GPU (FREE / TOTAL)    RAM (FREE / TOTAL)    ENGINES
gpu-box   online   yes        0.3.1        supported       12.3 GiB / 16.0 GiB   34.2 GiB / 61.2 GiB   vllm

$ capyctl list deployments
NAME           STATE    READY   REVISION   HOSTS
qwen3-8b       ready    1/1     1          gpu-box
llama-3.1-8b   parked   0/1     2          gpu-box
```

A parked deployment releases its GPU memory and wakes on the next request for
its route. When a request needs a model and
there is no room, CapyCTL parks or stops an idle one to make space.

Upgrade the server first, then the hosts one at a time.

## Documentation

- [`docs/guide/`](docs/guide/index.md): the user guide: engines (custom
  engines too), deployments, requests, parking and
  [driving CapyCTL from a controller](docs/guide/controller.md).
- [`docs/operations/install.md`](docs/operations/install.md): install,
  services, upgrades, rollback, exit codes and running in a container.
- [`docs/operations/configuration.md`](docs/operations/configuration.md):
  every setting, with its YAML field, flag and environment variable, and the
  one precedence rule (`--set`, then `CAPYCTL_SET__…`, then the named flag, then
  the named variable, then YAML, then the default).
- [`docs/operations/network-access.md`](docs/operations/network-access.md):
  the inference endpoint on your network, its API key, and a TLS proxy.
- [`docs/operations/data-retention.md`](docs/operations/data-retention.md):
  what CapyCTL keeps about requests, where and for how long.
- [Latest release notes](https://github.com/edurdias/capyctl/releases/latest):
  what changed in the published release.
- [`docs/examples/`](docs/examples/): example server, host, standalone and
  deployment documents. A test checks that `capyctl validate config` accepts
  them; they show the schema and are not tested engine recipes.
- [`site/`](site/): the project website, built from these documents.
- [`docs/SPEC.md`](docs/SPEC.md): the authoritative requirements and
  architecture.
- [`docs/design/adr/`](docs/design/adr/): architecture decision records.
- [`docs/runbooks/f2-current-status.md`](docs/runbooks/f2-current-status.md):
  the contributors' record of what is done and what is pending.

## Contributing

Start with [CONTRIBUTING.md](CONTRIBUTING.md) for setup, tests and pull requests.
Use [SUPPORT.md](SUPPORT.md) for questions, bug reports and feature feedback, and
[SECURITY.md](SECURITY.md) for private vulnerability reporting. Everyone
participating follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

Licensed under [Apache-2.0](LICENSE); see [ADR 0006](docs/design/adr/0006-license.md).
