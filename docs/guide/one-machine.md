# Run on one machine

`keystone start standalone` runs everything on one machine, in one process.

You need Keystone ([Install](install.md)), a vLLM, SGLang, TensorFold or llama.cpp installation (here
`~/venvs/vllm`; [Install an engine](install-engines.md) shows how) and a model: a checkpoint directory in `~/models` (here
`~/models/Qwen3-4B`), or a Hugging Face repository.

## 1. Add your engine

```bash
keystone engine add ~/venvs/vllm
```

```text
Registered vllm (vllm 0.31.0)

  Executable     /home/me/venvs/vllm/bin/vllm
  Deep park      enabled
  CUDA           /usr/local/cuda
  Engines file   /home/me/.config/keystone/engines.yaml (revision 1)
  Published      when keystone starts
saved to /home/me/.config/keystone/engines.yaml (revision 1); start keystone (`keystone start standalone`) to use it
no keystone answered on /home/me/.local/state/keystone/control.sock; if it is already running with another --state-dir or --config, restart it to publish this profile, and pass the same option to `keystone engine`
```

Keystone is not running yet, so it saves the engine for the first start. More in
[Add an engine](engines.md).

## 2. Start

```bash
keystone start standalone
```

```text
keystone 0.4.0 standalone ready

  Inference     0.0.0.0:8443 (API key required)
  Management    127.0.0.1:7443
  Engines       vllm
  State         /home/me/.local/state/keystone
  Credentials   /home/me/.local/state/keystone/identity/credentials
```

On a terminal Keystone prints this text. Started as a service, or with its output
piped to a file, it prints one JSON object per line instead; add `--format
text` or `--format json` to choose.

Keystone reads your GPU, creates `~/models` if it is missing, and writes an API key
to the credentials file. The endpoint listens on port 8443 of every interface
and answers only requests that carry the key. Leave Keystone running and open a
second terminal.

One role owns a state directory at a time. A second `keystone start standalone`
on the same one starts nothing and exits 6 ([Errors](errors.md)):

```text
error [controller_owned]: state directory is already owned by another running role (Resource temporarily unavailable (os error 11)); use the existing role or choose a different state directory
```

If you choose a separate or temporary state directory with `--state-dir` or
`KEYSTONE_STATE_DIR`, the directory and every ancestor above it must be owned by
you or root with no group- or world-write bits (see
[Layout](../operations/install.md#layout)). The sticky bit is not an exemption
and a `0700` child under `/tmp` or `/var/tmp` is still refused; use a private
directory under your home instead, such as `mkdir -m 700 ~/keystone-test` with
`--state-dir ~/keystone-test/state`.

## 3. Deploy a model

Save this as `my-model.yaml`:

```yaml title="my-model.yaml"
name: my-model
engine: vllm
model: Qwen3-4B
```

`model` is a directory under `~/models`. To download from Hugging Face
instead, write `model: {hf: Qwen/Qwen3-4B-Instruct-2507}`. Keystone sizes the
memory from the checkpoint and your GPU; [Deploy a model](deploy.md) has
the details.

```bash
keystone deploy model --file my-model.yaml --activate --wait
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
```

```bash
keystone list deployments
```

```text
NAME       STATE   READY   REVISION   HOSTS
my-model   ready   1/1     1          gpu-box
```

The first start of a new checkpoint takes longer: Keystone reads the files once
to fingerprint them, then starts the engine.

## 4. Send a request

```bash
KEY=$(sed -n 's/^api_key: //p' ~/.local/state/keystone/identity/credentials)
curl -s http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "my-model", "messages": [{"role": "user", "content": "Hello"}]}'
```

```text
{"choices":[{"finish_reason":"stop","index":0,"message":{"content":"Hello! How can I help you today?","role":"assistant"}}],"created":1790466091,"id":"chatcmpl-1","model":"my-model","object":"chat.completion"}
```

From another computer, use this machine's address instead of `127.0.0.1`,
with the same key.

That's it: one model behind an OpenAI-compatible endpoint.

## See also

- [First model on each engine](engines.md#first-model-on-each-engine): vLLM, SGLang and TensorFold, with their deployment files.
- [Make a request](requests.md): streaming, the Python client, other machines.
- [Parking and switching](parking.md): more models than your GPU holds.
- [Run on several machines](several-machines.md).
