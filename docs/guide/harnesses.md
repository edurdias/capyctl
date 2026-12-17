# Configure a coding agent

In 0.3.0, `keystone pi`, `keystone omp`, and `keystone opencode` write a `keystone` provider in your agent's configuration. Run the command as the user who runs the agent, not with `sudo`. It does not install or launch the agent, start Keystone, or wake a model. A successful set-up is not a test of inference.

## Set up a local provider

Start with a running server or standalone role and at least one chat deployment. For Pi:

```sh
keystone pi --dry-run
keystone pi
keystone pi --status
```

For omp or OpenCode, use `keystone omp` or `keystone opencode` in place of `keystone pi`. Review the proposed change and answer `y` to apply it. The default answer is no. In a script, preview first, then use `--yes --json`. Use `--config` or `--state-dir` to select the local role if needed.

When inference authentication is on, Keystone creates a named key such as `pi-3f9a2c`. The first preview cannot list what a key that does not yet exist can see. After confirmation Keystone uses the new key to read `/v1/models`. Only public chat route IDs go into the provider, including parked routes. The report gives the path, route IDs and key ID, never the secret. A known context size comes from the deployment; the output-token limit is a client budget, not a measured engine limit. Unknown context uses the agent's defaults. A role with authentication off gets no key. A role without named-key management refuses with `unsupported` (exit 5).

`--dry-run` writes nothing and creates no key. This preview is from a 0.3.0 standalone role with authentication on, serving inference on port 28443 instead of the default 8443, before any set-up:

```text
pi: configure (preview)
file: /home/me/.pi/agent/models.json
endpoint: http://127.0.0.1:28443/v1
key_action: create
key_name: pi-a1f7dd
discovery: The new key's chat routes will be read after confirmation.
registration_file: /home/me/.config/keystone/harnesses/pi/registration.json
key_file: /home/me/.config/keystone/harnesses/pi/key-01a25cad2696b117109020d3eaa1f7dd
configured: false
conflict: false
```

For an HTTP endpoint the command also writes `connection is not encrypted` to standard error. `keystone pi --status` on the same machine, still before set-up:

```text
pi: status
file: /home/me/.pi/agent/models.json
registration_file: /home/me/.config/keystone/harnesses/pi/registration.json
configured: false
conflict: false
```

Select `keystone/<route>` in the agent. To set it as the startup default, add `--make-default <route>` during set-up. Otherwise set-up leaves the default alone.

If an earlier registration gets HTTP 400 because the `store` field is not accepted, run `keystone pi --refresh` or `keystone omp --refresh`. The updated provider tells the agent to omit that field. Keystone does not serve stored completions.

## Files and conflicts

| Agent | Default provider file | Optional default setting |
|---|---|---|
| Pi | `~/.pi/agent/models.json` | `settings.json` |
| omp | `~/.omp/agent/models.yml` (or an existing `models.yaml`) | `config.yml` |
| OpenCode | `$XDG_CONFIG_HOME/opencode/opencode.json` (default `~/.config/opencode/opencode.json`) | `opencode.json` (`model`) |

`PI_CODING_AGENT_DIR` (for Pi and omp), `OPENCODE_CONFIG_DIR` (for OpenCode), or `--harness-dir DIR` selects the agent directory. For a named omp profile, pass its agent directory. If omp still has a legacy `models.json`, let omp migrate it first. If OpenCode has an `opencode.jsonc` file, convert it to `opencode.json` before set-up so comments are not stripped. For Pi, remove any saved `keystone` credential in Pi before set-up: it would override the new provider's key.

Before using `omp --make-default`, start omp once if its directory still has `settings.json` or `agent.db` but no `config.yml` or `config.yaml`. Otherwise omp would stop reading your old settings. If migration leaves no settings, create an empty `config.yml` and retry. To configure just the provider, omit `--make-default`.

The provider refers to a separate 0600 key file under `$XDG_CONFIG_HOME/keystone/harnesses/<harness>` (default `~/.config/keystone/harnesses/<harness>`). Keep that directory private. A single registration belongs to each agent per user. Subsequent set-up and refresh reuse its key.

If `providers.keystone` (or `provider.keystone` in OpenCode) already belongs to you or a managed field has changed, the command names the conflict and writes nothing. To replace it, first review `--force --dry-run`, then use `--force`. Keystone saves the whole original file to a new private backup before replacing the entry. It refuses symlinks, hard-linked files, duplicate keys, and syntax it cannot safely edit even with `--force`. See [exit codes and errors](errors.md).

## Refresh or remove

```sh
keystone omp --refresh --dry-run
keystone omp --refresh
keystone omp --remove
```

`--status` reads local files only. `--refresh` shows added and removed chat routes and changes to their limits; it does not change your default. `--remove` undoes the provider configuration and asks the original local role to revoke the registration's key by ID. If you have made other edits, removal keeps those changes and retains the backup. An edited default stays as you set it.

After an interruption, run `--status`. For an interrupted file change, repeat the command: it recovers the files first, then performs the requested operation. For an interrupted key delivery, run `--remove`. If the role created the key but never returned its ID, verify the candidate in the original role's key list before revoking it: names alone are not proof of ownership. When a corrupt registration prevents automatic removal of the provider, `--remove --force` reports the entry and key reference to remove manually.

A restart does not change which store owns the key. If a restored backup retains the store identity, removal still revokes by ID; an ID absent from that backup is already gone there. A recreated store, or a restore that rotates its identity, is different: refresh refuses it, and removal undoes the local configuration without revoking on the replacement. Ask the owner to check the original and any restored copy that may still accept the key. Confirm revocation only after the ID no longer works on those stores.

## Use a separately owned role

Ask its owner to create a named inference key for this agent and deliver the key and its stable `ik_…` ID privately. Pass `--endpoint` (an HTTP or HTTPS URL ending in `/v1`), `--key-id`, and either `--key-file` or `--key-stdin`. The source file must be 0600 in an owner-only 0700 directory. Never put the secret in a command argument. HTTP, even on loopback, is not encrypted; HTTPS verifies the certificate.

```sh
keystone pi --dry-run --endpoint http://gpu-box:8443/v1 \
  --key-id ik_01M9EATKGE7VF5WD74WCFPK9GR --key-file "$HOME/.keystone-keys/pi.key"
keystone pi --endpoint http://gpu-box:8443/v1 \
  --key-id ik_01M9EATKGE7VF5WD74WCFPK9GR --key-file "$HOME/.keystone-keys/pi.key"
```

`gpu-box` and the ID stand for the owner's machine and the key they created. To take the key from another program instead of a file, pipe it in with `--key-stdin`. Standard input is then not a terminal, so the command cannot ask for confirmation: review the preview first, then pass `--yes`. Here `pass show` stands for whatever prints the key:

```sh
pass show keystone/pi | keystone pi --yes --endpoint http://gpu-box:8443/v1 \
  --key-id ik_01M9EATKGE7VF5WD74WCFPK9GR --key-stdin
```

Set-up reads `/v1/models` with the delivered key. If it sees no chat route, the command stops with `harness_no_chat_models` (exit 2) and writes nothing.

Removal deletes the local key copy. If Keystone cannot revoke the key, the command exits 3 and keeps its ID. Ask the original role owner to revoke **that ID**, then run `keystone pi --remove --revocation-confirmed` (or the omp or OpenCode equivalent).

## What a live check must prove

Each adapter has one recorded live check, all run on 2026-12-09 and listed in the [0.3.0 release notes](../operations/release-notes-0.3.0.md):

- Pi 0.84.4 and omp 19.4.5 each passed `scripts/live/harness/check.py` against vLLM 0.35.0 on one x86-64 laptop GPU, with a Qwen3-4B deployment at 16,384 tokens of context. They ran on pre-release builds of 0.3.0; omp ran on the installed 0.3.0-rc.1 binary.
- OpenCode 1.19.6 passed it against a llama.cpp 0.7.0 build on one aarch64 unified-memory GB10 host, with Qwen3-4B Q4_K_M (GGUF) at 40,960 tokens of context, on the 0.3.0 release binary.

Each check is one prompt on one engine and one model. It covers key creation, the exact challenge answer returned through the agent, a matching request in the router log, the key refused with HTTP 401 after removal, and the agent's other settings restored byte for byte.

Not checked for any adapter: a tool-call round trip and a parked-model wake. The check sends one prompt that asks for a token back, and it requires a deployment that is already Ready. OpenCode on small context windows is not checked either. OpenCode 1.18.33 looped in auto-compaction on deployments with 16,384 and 24,576 tokens of context, and those sizes were not retried with 1.19.6. CPU and Fake-engine tests are not qualification.

For a new check, record the exact harness and engine versions and model, select a discovered `keystone/<route>` and send a short prompt from the harness itself. Verify the answer came through Keystone from that real model. Then remove the provider, check that other settings survived and the old key is refused on a new request. A model list or a written configuration file is not sufficient. Claims about tool use or parked-model wake need a real tool-call round trip or a real parked wake and answer, respectively.

The repository includes `scripts/live/harness/check.py`. Run its `--help` for the inputs. It uses a temporary agent directory, the installed harness binary, a running keyed standalone role, and that role's JSON request log. The role writes its `router_selection` events to standard error, so capture both of its output streams in the file you pass as `--request-log`. It checks the deployment's pinned engine against the role's measured installation and published engine version. Run it separately for `pi`, `omp`, and `opencode` and retain the successful receipts before claiming live qualification. It installs nothing and does not start a model.

The check creates a private run directory beside the request log. If that location is read-only or you collect artifacts elsewhere, pass `--evidence-dir DIR`. The directory contains the agent's stdout, stderr and exit status for the version check, model listing and prompt. The delivered key is redacted before the prompt output is written. Keep the directory private; it is independent of the temporary agent home.
