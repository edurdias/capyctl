# ADR 0052 — Built-in coding-agent harness set-up

**Status:** Accepted (owner decision, 2026-12-04; 0.3.0).
**Amends:** SPEC §§14–15 (a harness-first CLI exception and per-user client configuration); ADR 0050's external Configure agent integration, not its credential authority.
**Related:** [ADR 0021](0021-terminal-output.md), [ADR 0019](0019-discrete-gpu-and-network-endpoint.md), ADR 0050 ([named inference keys](https://github.com/edurdias/capyctl/blob/docs/adr-named-inference-keys/docs/design/adr/0050-named-inference-keys.md)), and [ADR 0046](https://github.com/edurdias/capyctl/blob/feat/desktop-status/docs/design/adr/0046-desktop-status.md) on its implementation branch.

## Context

The owner decided on 2026-12-04 that Configure agent belongs in CapyCTL itself: `capyctl <harness>` sets that coding agent up to use this machine's models, and `--remove` undoes it. It works on any Linux, with or without a desktop; a desktop integration only adds a menu entry that runs the command. It configures only: it never launches the harness, installs it, starts CapyCTL or starts a model. This is a design, not a claim that the commands work in 0.2.x.

The existing external script writes only Pi's `providers.capyctl` entry, with a managed marker, an inference base URL, `api: "openai-completions"`, a command-backed key reference and chat model IDs. It refuses an unmarked provider, unsafe files and JSON with comments, takes a one-time private backup and restores the original when nothing else changed. Its tests use stand-in HTTP responses; they do not show that a real engine works with Pi.

CapyCTL contracts I use: the clap grammar is action-first (`deploy model`, `start deployment`), so a harness-first command is a deliberate exception. `local_role.rs` resolves `--config`, `CAPYCTL_CONFIG`, then recorded local role state, and the role's inference bind comes from typed settings (a wildcard bind becomes the matching loopback destination). `GET /v1/models` lists enabled public route IDs with `capyctl.api` and wakes nothing; it does not say whether a route is Ready or give context or output limits. `list deployments --json` exposes context and its source, state and activation.

## Decision

### 1. Short form, explicit operations

| Form | Meaning |
|---|---|
| `capyctl <harness>` | Preview and confirm set-up, or reconcile an existing registration. Never runs the harness. |
| `capyctl <harness> --refresh` | Fetch the current chat model list and preview its changes. |
| `capyctl <harness> --status` | Read local registration and configuration only; no network, role or key access. Absence is `configured: false`, not a failure. |
| `capyctl <harness> --remove` | Preview and undo the recorded configuration; revoke its key when authorized. |
| `--dry-run` | With set-up, refresh or remove: show the plan and change nothing. |

`--refresh`, `--status` and `--remove` are mutually exclusive. Every form accepts `--json`. Mutations show a redacted plan and ask once, default No; `--yes` accepts it, and a mutation without a terminal or `--yes` is `not_interactive`. Set-up options: the existing `--config` and `--state-dir` for local role selection; `--endpoint URL` (ending in `/v1`) with `--key-file FILE` or `--key-stdin` and `--key-id ID` for a remote or separately owned role; `--make-default MODEL`; `--force` (§5); and `--harness-dir DIR` for the harness's user configuration directory. Keys are never arguments. One registration per harness per OS user.

I implement each harness as an explicit clap command, not an external-subcommand dispatcher. An unknown name is refused before any filesystem or network work (exit 2), with no PATH lookup, plugin execution or prefix matching. I reserve each accepted harness name against future verbs; a later collision needs its own namespace decision. The owner kept the short form over `capyctl agent <harness>`.

### 2. Scope: as many agents as can be made to work

0.3.0 aims to set up **as many coding agents as can be made to work**, in this order: **Pi first, then omp, then OpenCode**, then others only where the protocol CapyCTL serves is enough. **A harness is claimed only after a real request from that harness has gone through CapyCTL to a real engine and model**, with its version recorded; a written file, a model list or a stand-in response is not that. Each adapter also needs its inverse checked. A harness that has not passed is not advertised; the command refuses its name as unsupported.

CapyCTL serves OpenAI-style chat completions (and embeddings and extraction on their own routes). What follows is what I verified from each harness's own documentation; the rest is stated as unverified, and none of it is a promise.

| Harness | Verified | Unverified |
|---|---|---|
| Pi | JSON `models.json` under `$PI_CODING_AGENT_DIR`, default `$HOME/.pi/agent`: `providers.<name>` with `baseUrl`, `api`, `apiKey` (a `!command` is run at request time) and `models[]`. Stored `auth.json` credentials take precedence. [Configuration](https://github.com/badlogic/pi-mono/blob/main/packages/coding-agent/docs/models.md). | The marker's behavior in the supported Pi version, tool-call behavior with real models, every claim above until the real request has passed. |
| omp | YAML `models.yml` (or `models.yaml`; an old `models.json` is migrated by omp) in the agent directory, `~/.omp/agent` by default, changed by `PI_CODING_AGENT_DIR` or `--profile`; per user, no project file. A provider is `providers.<name>` with `baseUrl`, `api: openai-completions`, `apiKey` and `models[]` (`id`, `contextWindow`, `maxTokens`). `apiKey` starting with `!` is a shell command whose output is the key, otherwise an environment variable name, otherwise the literal text. `auth: none` is allowed. `discovery: {type: openai-models-list}` can fetch the list from `/v1/models`. Its documented checks are `omp models <provider>` and `omp -p --model <provider>/<id> "Reply with only OK"`. Role assignments live in `config.yml`, not here. [Custom models](https://omp.sh/docs/custom-models); [models reference](https://github.com/can1357/oh-my-pi/blob/main/docs/models.md). On the workstation where I wrote this, `omp --help` (v19.4.3) lists `models`, `--model`, `--api-key`, `--profile` and `PI_CODING_AGENT_DIR` as the documentation says; I changed no omp file or setting. | Whether an unknown provider field is accepted without a warning (so no in-file marker until shown); whether an edit can preserve YAML comments (otherwise the adapter refuses a file it cannot edit without loss, as Pi's JSON adapter refuses comments); whether omp's own discovery would list non-chat routes (so I write the filtered chat list, not `discovery`); how `--profile` directories are chosen for set-up; tool use with local models; the real request. |
| OpenCode | JSON or JSONC `opencode.json` in `$HOME/.config/opencode` with an OpenAI-compatible provider block. [Configuration](https://opencode.ai/docs/config). | Version-specific schema, key delivery without exporting a variable, reversible merge, the real request. |
| Aider, Continue | Aider: YAML `$HOME/.aider.conf.yml` with `openai-api-base` and `openai-api-key`. Continue: YAML `$HOME/.continue/config.yaml` with an OpenAI-compatible `models[]` entry. | Private key delivery, comment-preserving edits, coding suitability, the real request. Candidates after the three above. |
| Claude Code | Gateway settings in `$HOME/.claude/settings.json`; its documented gateway check calls `/v1/messages`. [Gateway](https://code.claude.com/docs/en/llm-gateway-connect). | **Expected to be impossible today:** it speaks Anthropic's Messages protocol, which CapyCTL does not serve; I add no translation gateway. It becomes possible only if that protocol is served. |
| Codex CLI | `$CODEX_HOME/config.toml` with `model_providers.<id>`. [Reference](https://developers.openai.com/codex/config-reference). | **Expected to be impossible today:** its current reference accepts only `wire_api = "responses"`, which CapyCTL does not serve. Same condition as above. |

Internally, each adapter implements the same few responsibilities: locate the user's configuration files without running the harness, read them with bounds, plan the change as a pure comparison, write atomically, record what was written, and compute the inverse from that record. The common layer owns consent, key authority, discovery, locking and redaction. A new adapter must prove all of them and its wire protocol before it is advertised. I choose this over shelling out to the old script or a public plugin system, either of which would keep a second credential and file-safety implementation.

### 3. Offer the public chat routes, including parked models

The set-up offers the exact route IDs returned by the authenticated `/v1/models` that are chat (`capyctl.api == "chat"`; a discovery shape without the field means chat), including parked routes, not checkpoint names and not Ready-only. State and `activation: explicit` are shown as information; whether a later request wakes, starts or is refused is CapyCTL's decision. Embeddings, decisions and extractions are excluded. The key's own view decides what is listed.

For metadata, I use the local snapshot's positive `context.tokens` when a route joins unambiguously to its deployment, and write the harness's context field only when known; a new model gets `maxTokens = min(16384, floor(contextWindow / 2))`, labelled a client budget. If context is unknown I leave it out and say the harness's own defaults apply. I infer no vision, reasoning, tool support, prices or compatibility block from a model's name. Pi receives `providers.capyctl` with `name`, `baseUrl`, `api: "openai-completions"`, `apiKey` as a shell-quoted `!cat -- FILE` reference to the private key file, and `models[].id`, plus an `x-capyctl-managed` marker carrying the registration ID. omp receives the same provider shape in `models.yml`, ownership tracked only by the private record until a marker is shown to be safe.

Refresh is explicit only: no timers, login hooks or watchers. It shows added and removed IDs and metadata changes, keeps the user's fields for surviving IDs, and never changes the default silently. No chat models, an oversized or malformed response (limits: 15 s, 1 MiB), a timeout or a refused key leaves the configuration unchanged.

### 4. Its own named key, and plain HTTP

Each registration uses **its own named inference key** under ADR 0050, named `<harness>-<six hex characters of the registration ID>`, for example `pi-3f9a2c`. No quotas, model list or expiry exist to set.

| Situation | Set-up | Remove |
|---|---|---|
| Local role, administrator credential available through normal resolution | Create the key; save the one-time secret to a private file; record its stable ID. | Revoke that ID, then undo the files. Never revoke by name alone. |
| Remote or separately owned role | The owner creates the key and delivers it privately; pass `--key-file` or `--key-stdin` with `--key-id`. No management credential is stored. | Undo locally; keep a non-secret pending-revocation record until the owner revokes the ID (`--remove --revocation-confirmed` records that they did). |
| Role without named keys | Refused as unsupported; supply an explicit endpoint and key. I never copy the shared key or use an administrator token. | Files only. |
| Authentication off | No key; the harness's no-key placeholder. | Files only. |

Per-user state lives under `$XDG_CONFIG_HOME/capyctl/harnesses/<harness>` (default `$HOME/.config/capyctl/harnesses/<harness>`): directories 0700, key, backup and record 0600, created exclusively and without following links, never relying on the umask. The harness file holds only a reference to the key file, never the key. Desktop `manage` grants can manage keys under ADR 0050, but this command does not borrow them or browser cookies; automatic creation and revocation use the local administrator credential only, after checking that the answering role is the one recorded.

If revocation cannot happen, remove still undoes the local files and deletes the key copy, but exits nonzero with `revocation: "pending"` and the key ID, and never says "revoked". If discovery or delivery fails after the key was created, I revoke the new key and keep a pending record if that fails.

I accept HTTP and HTTPS inference URLs to any address, with no allowlist. For every HTTP connection, text mode prints exactly one line, **`connection is not encrypted`**, and JSON carries one matching warning; this includes loopback. HTTPS keeps certificate verification. I reject URL credentials, query and fragment. No mode prints a shared-key notice.

### 5. Conflicts: never overwrite the user's edits, unless forced

By default **I never overwrite the user's edits**. Before any change I compare the current file with the last-written values in the private record. A provider entry named `capyctl` that I did not write (including the old script's), a managed field that no longer matches what I wrote, an edited endpoint, key reference or marker, or a missing or corrupt record is a **conflict**. A conflict refuses the whole command before any write, with `harness_config_conflict` naming the file and field and saying how to resolve it or to use `--force`. A harness file that is a symbolic link, hard-linked, owned by someone else, unparsable, or (for JSON) containing comments or duplicate keys is refused as `harness_storage_unsafe` even with `--force`.

I also refuse files and directories writable by other users, including through a shared group. Group write is allowed for the owner's private group. A root-owned sticky ancestor such as `/tmp` is allowed, but not as a substitute for the user's own directory. Key files still require 0600 in an owner-only 0700 directory.

**`--force`** replaces the conflicting CapyCTL entry (the `capyctl` provider and its models) with the planned one, **after saving a private backup** of the whole file: exclusive 0600, never overwritten, never printed, kept until removal succeeds. It touches no other provider, setting or default. With `--remove`, `--force` removes an entry whose fields the user changed, after the same backup. User-edited fields on a model I did not write are preserved either way. The old script's entry is replaced by `--force`; its key file and launcher are left alone.

Otherwise the file work is conservative. Writes are atomic: a private temporary file, a recheck of the target's identity just before the rename, then a sync of the parent. Unrelated providers, order and, where the format allows, indentation are preserved. `--make-default` records the previous default and restores it on removal only if the user has not changed it since. Removal restores the original bytes and mode when nothing else changed; otherwise it subtracts only what I wrote and keeps the backup. A per-registration lock serializes CapyCTL runs only; a concurrent edit by another program is detected and the command asks to be retried. I refuse to run as UID 0, including through `sudo`: a root-owned role's owner delivers a key to the unprivileged user instead.

### 6. Failure vocabulary

I use the existing exit-status table; the harness-specific codes below must be added to the errors guide with the feature.

| Exit | Code | Recovery |
|---|---|---|
| 0 | Completed, no-op, dry-run or status | Status is not a live check. |
| 2 | `invalid_config`, `declined`, `harness_not_configured`, `harness_no_chat_models`, `harness_config_conflict`, `harness_storage_unsafe` | Fix the argument, deploy a chat model, resolve the named conflict or use `--force`. |
| 3 | `unauthorized`; `harness_revocation_pending` | Supply the key or ask the role owner; the pending key ID is kept. |
| 5 | `unsupported` (role without named keys, unsupported harness version) | Use a supported version or an explicit endpoint. |
| 13 | `internal` (I/O failure, unreachable role, invalid discovery response) | Retry; the failed stage is named. |
| 23 | `not_interactive` | Review with `--dry-run`, then pass `--yes`. |

## Implementation acceptance

**T73–T75** cover grammar, consent and root refusal; discovery and refresh (chat routes, parked models, bounds, no activation); key creation, delivery, reuse, rollback and pending revocation, with no secret in output, arguments or logs; files and inverse (conflicts with and without `--force`, backups, permissive umask, links, interrupted writes); and no work on login or installation. **CPU and Fake-engine tests are not qualification.** Each harness is claimed only after a real request through a real engine, recorded with exact versions, and its inverse is checked; a tool-capable claim needs a real tool-call round trip, and parked-model behavior needs a real wake and request.

## Owner decisions, 2026-12-04

1. The short form `capyctl <harness>` is kept.
2. Scope: as many coding agents as can be made to work for 0.3.0: Pi first, then omp (added by the owner), then OpenCode, others only where the protocol CapyCTL serves is enough; each claimed only after a real request through a real engine. Claude Code and Codex are expected to be impossible today (Messages and Responses protocols), without a promise either way.
3. Conflicts: never overwrite the user's edits by default; `--force` replaces conflicting entries after saving a backup.
4. Keys: each harness registration has its own named key under the simplified ADR 0050.
5. Plain HTTP is allowed to any address, with one "not encrypted" line.
