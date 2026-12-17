# Install

## Requirements

You need Linux on x86-64 or ARM64, an NVIDIA GPU with its driver
(`nvidia-smi` works), and a vLLM, SGLang, TensorFold or llama.cpp installation,
or another inference server you run as a [custom engine](engines.md#custom-engines).
The GPU can be a discrete card or a unified-memory machine; the steps are the same.

The release binaries link the C library dynamically and, from 0.3.0 on, are
built on Ubuntu 22.04 for **glibc 2.35 or newer**. Ubuntu 22.04 (glibc 2.35),
Debian 12 (2.36), Ubuntu 24.04 (2.39) and Debian 13 (2.41) are supported;
musl-based systems such as Alpine cannot run the binaries, and there is no
static build. Earlier 0.2.x archives were built on Ubuntu 24.04 for glibc 2.39
or newer. Check yours with `ldd --version` or `getconf GNU_LIBC_VERSION`.

The installer checks before it places anything. On a glibc older than the
archive requires it refuses when the binary cannot start there, and otherwise
warns if a weak symbol needs a newer glibc. Releases before the check existed
(0.2.1 and earlier) give no such warning, but the installer still runs the
downloaded binary's version check before placing anything and refuses if that
fails ([the installer's C library check](installer.md#the-c-library-check)).

## Install

```bash
curl -fsSL https://labs.shardio.ai/keystone/install.sh | sh
```

To install a particular release, name it (optional; without it you get the
latest release):

```bash
curl -fsSL https://labs.shardio.ai/keystone/install.sh | sh -s -- --version v<version>
```

This installs one binary, `~/.local/bin/keystone`, after checking it against the
release's checksums. Make sure `~/.local/bin` is on your `PATH`, then check:

```bash
keystone --version
```

It prints the name and the version. `keystone version` prints the same line and the
commit the release was built from, which is worth including in a bug report:

```bash
keystone version
```

```text
keystone 0.3.0
commit: 75da757cc6917613ba20fafd3bb86839d2003f89
```

```bash
keystone version --json
```

```text
{"commit":"75da757cc6917613ba20fafd3bb86839d2003f89","name":"keystone","prerelease":false,"version":"0.3.0"}
```

A development or release-candidate build (a version with a suffix, such as
`0.3.0-dev`) reports `"prerelease": true` and adds a third text line,
`build: prerelease (not a published release)`.

Next: if you have no engine yet, [Install an engine](install-engines.md);
then [Run on one machine](one-machine.md).

## Upgrade

Run the same command with the new version, then restart Keystone. Running models
keep serving through the restart. With
[several machines](several-machines.md), upgrade the server first, then the
GPU machines one at a time.

### Upgrading to 0.3.0

0.3.0 changes the state store. Once 0.3.0 has opened a store, no 0.2.x binary
opens it again, so going back needs a backup taken before the upgrade. From
0.2.x, upgrade in this order:

1. Stop Keystone: Ctrl-C in its terminal, or
   `systemctl --user stop keystone-standalone` for the service. The engines keep
   running; the endpoint is down until Keystone starts again.
2. Back up the state directory. The archive holds your credentials, so the
   command keeps it private:

   ```bash
   (umask 077 && tar -C ~/.local/state -czf ~/keystone-state-before-0.3.0.tar.gz \
     --warning=no-file-ignored keystone)
   ```

3. Install 0.3.0 with the install command above.
4. Check the state with the new binary. Nothing is written:

   ```bash
   keystone preflight --state-dir ~/.local/state/keystone --role standalone --json | jq -c .binary
   ```

   ```text
   {"store_max":70,"store_min":0,"version":"0.3.0"}
   ```

   `store_max` is the store version 0.3.0 writes: 70. In the full report, a
   0.2.x store that was stopped normally shows `store.stamp` 66 and
   `store.compatibility` `upgrade_needed`, and the command exits 0. Exit 6
   with `controller_owned` means Keystone is still running on that directory;
   stop it first.
5. Start Keystone. The first start updates the store.

What else changes for an installation that ran 0.2.x:

- **Going back.** A 0.2.x binary refuses the updated store with
  `store_from_newer_version` (exit 5). To return to 0.2.x, stop Keystone, install
  the old version and restore the backup.
- **TensorRT-LLM is no longer built in.** A saved TensorRT-LLM deployment
  stays readable and removable, but starting it is refused with
  `engine_unavailable_in_release:tensorrt_llm` (exit 5). Select a supported
  [engine](engines.md) profile before starting it again.
- **Your API key keeps working.** It is now the key named `default`, beside
  the [named keys](requests.md#the-api-key) you can create for each client.
- **vLLM and SGLang always load models offline.** A local model directory must
  already hold every file the model needs. One without a config or tokenizer
  file is refused before the engine starts, with `source_incomplete:config` or
  `source_incomplete:tokenizer`
  ([what the source must hold](../operations/configuration.md#what-a-vllm-or-sglang-source-must-hold)).
- **The binaries need glibc 2.35 or newer** ([Requirements](#requirements)).
  Ubuntu 22.04 and Debian 12 now run them.

The [operations guide](../operations/install.md#upgrading-to-030) has the same
steps for system services, servers and hosts.

### Upgrading to 0.1.0

Two things to know when upgrading from an earlier release candidate to 0.1.0:

- Nothing about the endpoint changes by itself. New configuration files
  listen on `0.0.0.0:8443` with the API key, but a file an earlier release
  generated keeps `127.0.0.1:8443`. To open it to the network, set
  `0.0.0.0:8443` in the file or start with `--listen 0.0.0.0:8443`.
- On a discrete card, Keystone now counts the card's memory apart from host RAM.
  The first start stops the engines the earlier release started, re-sizes
  each deployment for the card (its revision goes up by one) and prints which
  ones. The next request for each starts it from scratch. This happens once;
  unified-memory machines are not affected.

## In a container

A host or standalone role can also run as the main process of a container,
with the engines and models mounted in. Keystone publishes no image; the
[operations guide](../operations/install.md#running-in-a-container) shows
what to put in one, which mounts it needs, and how to stop it cleanly. So far
this has run with Docker on a unified-memory machine and on a discrete card;
Podman and a host joined to a server have not run in a container yet.

## Uninstall

```bash
curl -fsSL https://labs.shardio.ai/keystone/install.sh | sh -s -- --uninstall
```

Your state in `~/.local/state/keystone` and your models are kept.

## Build from source

You need stable Rust and the Protocol Buffers compiler, `protoc`, on your
`PATH`, on ARM64 as on x86-64 (for example
`sudo apt install protobuf-compiler`). Then, in a clone of the repository:

```bash
cargo build --release --locked -p keystone-cli
```

The binary is `target/release/keystone`.

To install for every user, pin a version or add a systemd service, see
[Installer options](installer.md).
