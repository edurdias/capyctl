# Configure a coding agent

In 0.3.0, `capyctl pi`, `capyctl omp`, and `capyctl opencode` write a `capyctl` provider in your agent's configuration. Run the command as the user who runs the agent, not with `sudo`. It does not install or launch the agent, start CapyCTL, or wake a model. A successful set-up is not a test of inference.

## Set up a local provider

Start with a running server or standalone role and at least one chat deployment. For Pi:

```sh
capyctl pi --dry-run
capyctl pi
capyctl pi --status
```

For omp or OpenCode, use `capyctl omp` or `capyctl opencode` in place of `capyctl pi`. Review the proposed change and answer `y` to apply it. The default answer is no. In a script, preview first, then use `--yes --json`. Use `--config` or `--state-dir` to select the local role if needed.

When inference authentication is on, CapyCTL creates a named key such as `pi-3f9a2c`. The first preview cannot list what a key that does not yet exist can see. After confirmation CapyCTL uses the new key to read `/v1/models`. Only public chat route IDs go into the provider, including parked routes. The report gives the path, route IDs and key ID, never the secret. A known context size comes from the deployment; the output-token limit is a client budget, not a measured engine limit. Unknown context uses the agent's defaults. A role with authentication off gets no key. A role without named-key management refuses with `unsupported` (exit 5).

Select `capyctl/<route>` in the agent. To set it as the startup default, add `--make-default <route>` during set-up. Otherwise set-up leaves the default alone.

If an earlier registration gets HTTP 400 because the `store` field is not accepted, run `capyctl pi --refresh` or `capyctl omp --refresh`. The updated provider tells the agent to omit that field. CapyCTL does not serve stored completions.

## Files and conflicts

| Agent | Default provider file | Optional default setting |
|---|---|---|
| Pi | `~/.pi/agent/models.json` | `settings.json` |
| omp | `~/.omp/agent/models.yml` (or an existing `models.yaml`) | `config.yml` |
| OpenCode | `$XDG_CONFIG_HOME/opencode/opencode.json` (default `~/.config/opencode/opencode.json`) | `opencode.json` (`model`) |

`PI_CODING_AGENT_DIR` (for Pi and omp), `OPENCODE_CONFIG_DIR` (for OpenCode), or `--harness-dir DIR` selects the agent directory. For a named omp profile, pass its agent directory. If omp still has a legacy `models.json`, let omp migrate it first. If OpenCode has an `opencode.jsonc` file, convert it to `opencode.json` before set-up so comments are not stripped. For Pi, remove any saved `capyctl` credential in Pi before set-up: it would override the new provider's key.

Before using `omp --make-default`, start omp once if its directory still has `settings.json` or `agent.db` but no `config.yml` or `config.yaml`. Otherwise omp would stop reading your old settings. If migration leaves no settings, create an empty `config.yml` and retry. To configure just the provider, omit `--make-default`.

The provider refers to a separate 0600 key file under `$XDG_CONFIG_HOME/capyctl/harnesses/<harness>` (default `~/.config/capyctl/harnesses/<harness>`). Keep that directory private. A single registration belongs to each agent per user. Subsequent set-up and refresh reuse its key.

If `providers.capyctl` (or `provider.capyctl` in OpenCode) already belongs to you or a managed field has changed, the command names the conflict and writes nothing. To replace it, first review `--force --dry-run`, then use `--force`. CapyCTL saves the whole original file to a new private backup before replacing the entry. It refuses symlinks, hard-linked files, duplicate keys, and syntax it cannot safely edit even with `--force`. See [exit codes and errors](errors.md).

## Refresh or remove

```sh
capyctl omp --refresh --dry-run
capyctl omp --refresh
capyctl omp --remove
```

`--status` reads local files only. `--refresh` shows added and removed chat routes and changes to their limits; it does not change your default. `--remove` undoes the provider configuration and asks the original local role to revoke the registration's key by ID. If you have made other edits, removal keeps those changes and retains the backup. An edited default stays as you set it.

After an interruption, run `--status`. For an interrupted file change, repeat the command: it recovers the files first, then performs the requested operation. For an interrupted key delivery, run `--remove`. If the role created the key but never returned its ID, verify the candidate in the original role's key list before revoking it: names alone are not proof of ownership. When a corrupt registration prevents automatic removal of the provider, `--remove --force` reports the entry and key reference to remove manually.

A restart does not change which store owns the key. If a restored backup retains the store identity, removal still revokes by ID; an ID absent from that backup is already gone there. A recreated store, or a restore that rotates its identity, is different: refresh refuses it, and removal undoes the local configuration without revoking on the replacement. Ask the owner to check the original and any restored copy that may still accept the key. Confirm revocation only after the ID no longer works on those stores.

## Use a separately owned role

Ask its owner to create a named inference key for this agent and deliver the key and its stable `ik_…` ID privately. Pass `--endpoint` (an HTTP or HTTPS URL ending in `/v1`), `--key-id`, and either `--key-file` or `--key-stdin`. The source file must be 0600 in an owner-only 0700 directory. Never put the secret in a command argument. HTTP, even on loopback, is not encrypted; HTTPS verifies the certificate.

Removal deletes the local key copy. If CapyCTL cannot revoke the key, the command exits 3 and keeps its ID. Ask the original role owner to revoke **that ID**, then run `capyctl pi --remove --revocation-confirmed` (or the omp or OpenCode equivalent).

## What a live check must prove

None of the adapters has a recorded live qualification here. For each one, record the exact harness and engine versions and model, select a discovered `capyctl/<route>` and send a short prompt from the harness itself. Verify the answer came through CapyCTL from that real model. Then remove the provider, check that other settings survived and the old key is refused on a new request. A model list or a written configuration file is not sufficient. Claims about tool use or parked-model wake need a real tool-call round trip or a real parked wake and answer, respectively.

The repository includes `scripts/live/harness/check.py`. Run its `--help` for the inputs. It uses a temporary agent directory, the installed harness binary, a running keyed standalone role, and that role's JSON request log. The role writes its `router_selection` events to standard error, so capture both of its output streams in the file you pass as `--request-log`. It checks the deployment's pinned engine against the role's measured installation and published engine version. Run it separately for `pi`, `omp`, and `opencode` and retain the successful receipts before claiming live qualification. It installs nothing and does not start a model.

The check creates a private run directory beside the request log. If that location is read-only or you collect artifacts elsewhere, pass `--evidence-dir DIR`. The directory contains the agent's stdout, stderr and exit status for the version check, model listing and prompt. The delivered key is redacted before the prompt output is written. Keep the directory private; it is independent of the temporary agent home.
