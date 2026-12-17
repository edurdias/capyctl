# Exit codes and errors

Every Keystone command exits 0 on success. On failure it prints one line to
standard error, `error [<code>]: <message>`, and exits with the status below.
With `--format json` the error is a JSON object with `code` and `message`.
`preflight` is different: negative results and inspection failures still print
their complete report to standard output, with `code`, `checks[]` and
`refusals[]` in JSON. I use its exit status together with that report, not a
missing JSON/error line.

| Exit | Code | What it means | What to do |
|---|---|---|---|
| 2 | `invalid_config` | A document or command argument is invalid. | Run `keystone validate config --file <file>` and fix what it reports. |
| 2 | `invalid_config` (`unknown_field`) | In 0.3.0, `local_engine.tensorrt-llm` and `engine_config.tensorrt-llm` are no longer settings. | Remove those keys. `KEYSTONE_TENSORRT_LLM_BIN` no longer configures an engine. |
| 2 | `inference_key_name_invalid` | The name or ID is not usable. | Use 1–32 lowercase letters, digits, hyphens, dots or underscores, starting with a letter or digit. `ik_` is reserved for IDs. |
| 2 | `inference_key_name_in_use` | An active key already has this name. | Pick a different name. |
| 2 | `inference_key_not_found` | No active key has that name or ID. | Check `keystone inference keys list`. |
| 2 | `inference_key_limit` | The role has 16 active keys. | Revoke an unused key first. |
| 2 | `inference_key_last` | Revocation would leave the role without an active key. | Create and install a replacement first. |
| 2 | `inference_key_delivery` | The secret could not be delivered privately. | Use a terminal or `--key-file` with a new file in an owner-owned 0700 directory. If cleanup was not confirmed, revoke the reported ID. |
| 5 | `unsupported` (inference keys) | The running role does not support named keys. | Upgrade the server or standalone role. Do not substitute the default key or an administrator token. |
| 2 | `harness_not_configured` | There is no registration to refresh or remove. | Use the short form to [configure the harness](harnesses.md). |
| 2 | `harness_no_chat_models` | The inference key sees no chat routes. | Deploy a chat model, then retry. Embeddings and extraction routes do not count. |
| 2 | `harness_config_conflict` | An entry belongs to someone else, a managed field changed, or another editor changed the file during set-up. | Inspect the named file and field. Retry after a concurrent edit, or review `--force --dry-run` before replacing a provider. |
| 2 | `harness_storage_unsafe` | The file or its directory is unsafe, or its syntax cannot be edited without loss. | Check ownership, links and permissions. Remove duplicate keys or simplify the named entry. `--force` does not bypass file safety. |
| 3 | `harness_revocation_pending` | The command could not confirm that the registration's key was revoked. | Retry `--remove` on the original role, not a replacement store. If its ID was never returned, verify the candidate before revoking it. After the owner confirms revocation, use `--remove --revocation-confirmed`. |
| 2 or 4 | `llamacpp_split_memory_unsupported` | Without `engine_config.memory.request`, `engine_config.memory.kv_cache` or `resources`, a new built-in llama.cpp deployment with a placement setting is refused before checkpoint work (exit 2). With a declared budget on a discrete card, a whole-model GPU-bound failure is refused after the first checkpoint measurement. Where that failure is a capacity refusal (the card cannot hold the model), the stored diagnostic keeps the closed capacity code leading, with the split explanation and remedies in its message, and `start` still reports `insufficient_device_memory` (exit 4). Where the declared GPU budget is smaller than the model's weights, the deployment is `checkpoint_unusable` (exit 2), as before. Any numeric `n_gpu_layers` needs a budget; zero means CPU-only, not a split. Unified memory keeps shared-pool accounting. On a discrete card, CPU-part host memory counts only through `resources.ram`. | Declare a budget for the built-in path. If the whole-model bound fails, raise the GPU budget so it holds the whole model, or register the binary with `keystone engine add --custom` and declare measured `resources.gpu` and `resources.ram` for a real split ([llama.cpp CPU-offload example](engines.md#example-llamacpp-cpu-offload)). |
| 2 | `not_found` | The deployment, instance or host named does not exist. | Check the name with `keystone list deployments` or `keystone list hosts`. |
| 2 | `deployment_already_running` | The targeted instances are already recorded as running; no new start was accepted. | Inspect status rather than starting them again. |
| 2 | `device_policy_mismatch` | A host's file describes a card that does not match the GPU it found. | Fix the `gpuN` entries of `resource_policy` to match `nvidia-smi -L`. |
| 2 | `missing_system_allocation` | A deployment that lists its own `resources` on a discrete card leaves out host RAM (`system`). | Add the `system` entry, or leave `resources` out and let Keystone size it. |
| 2 | `host_name_changed` | A standalone role's state belongs to the host it was first started under, named after the machine's hostname, and the hostname has changed since; a container gets a new hostname each time it is created. The message names the stored name and the current one. Nothing is changed. | Start it under the stored hostname: for a container, `docker run --hostname <stored name>` ([Running in a container](../operations/install.md#running-in-a-container)); on a machine, set the hostname back. |
| 2 | `group_placement_required` | A deployment with a `topology` and two or more `placement.hosts` also sets `host`, `selector`, `strategy` or `max_per_host`. | List the machines in `placement.hosts`, head first, and remove the other placement fields ([One model across machines](several-machines.md#one-model-across-machines)). A `topology` without `placement.hosts` runs on several GPUs of one machine instead ([One model on several GPUs](deploy.md#one-model-on-several-gpus)). |
| 2 | `group_topology_invalid` | `placement.hosts` repeats a machine, a dimension of `topology` is zero, the number of machines does not divide `tensor_parallel` × `pipeline_parallel`, or `topology: auto` names two or more machines (a group's shape is yours to state). | Fix `topology` or `placement.hosts`. |
| 2 | `topology_devices_mismatch` | `devices` names a different number of GPUs than `topology.tensor_parallel`, or any GPU beside `topology: auto`. | Name exactly as many GPUs as `tensor_parallel`, or leave `devices` out and let Keystone pick them. |
| 2 | `group_profile_mismatch` | The engine profile does not exist on one of the machines, or its build differs between them. | Register the same engine build under the same name on every machine. |
| 2 | `group_checkpoint_mismatch` | The model's files differ between the machines; the message lists each machine's digest. | Make the copies identical, or let Keystone download the model on each machine. |
| 2 | `group_model_path_mismatch` | A SGLang group with `residency: deep` has the model at different paths on its machines; the message names both. | Put the model at the same path on every machine, or use `residency: restart_only`. |
| 2 | `peer_address_missing` | A machine named in `placement.hosts` declares no peer address. | Set `resource_policy.groups.peer_address` (or `--peer-address`) on that machine and restart Keystone there. |
| 2 | `peer_address_not_local` | The declared peer address is not on any network interface of that machine. | Declare an address the machine holds on its direct link. |
| 2 | `engine_env_reserved:<name>` | An engine environment variable Keystone sets itself (for example `NCCL_*`, `GLOO_*`, `MASTER_*`, `VLLM_HOST_IP`, `CUDA_VISIBLE_DEVICES`), any `LMCACHE_*` variable, which LMCache would read as configuration, or an engine tracing variable: `OTEL_*`, `SGLANG_TRACE_*`, `SGLANG_OTLP_*`, `TRACEPARENT` or `TRACESTATE`, in any case; on TensorFold's native line also `TENSORFOLD_MEMORY_RESERVE_GIB`, and the variables Keystone never passes to it: `TENSORFOLD_API_KEY`, `TENSORFOLD_REQUEST_LOG` (it writes every request to a file), `TENSORFOLD_CUDA_KERNELS`, `TF_CUDA_DEVICE`, `TF_CUDA_SEGMENTS` and `BRAVE_SEARCH_API_KEY`. | Remove it; Keystone renders these names ([the full list](../operations/configuration.md#engine-environment)). For engine tracing set `observability.tracing.engines: on` on the host ([Engine tracing](engines.md#engine-tracing)). On TensorFold native use `--segments` instead of `TF_CUDA_SEGMENTS`. |
| 2 | `engine_env_not_approved:<name>` | A deployment sets an engine variable the engine profile does not approve (on some machine of a group). | Approve it with `keystone engine add ... --approve-env <name>` on every machine, or remove it ([Engine variables](engines.md#engine-variables)). |
| 2 | `engine_env_conflict:<name>` | The same variable is in the file and on the command line. | Give it one way only. |
| 2 | `custom_field_unsupported:<field>` | A deployment on a custom engine states something the engine's manifest owns: `extra_args`, `accept_extra_args`, a tool-call or reasoning parser, `memory`, a draft model or a typed engine field such as `dtype` or `max_concurrent_requests`. | Remove it; a custom engine's deployment states only `engine_config.context_length` and `engine_config.env` ([Custom engines](engines.md#custom-engines)). |
| 2 | `custom_placeholder_unset:context_length` | The custom engine's manifest uses `{context_length}` and the deployment states no `engine_config.context_length`. | Add `engine_config.context_length` to the deployment. |
| 2 | `custom_value_invalid:<placeholder>` | A deployment on a custom engine gives `{served_name}` (its first route) or `{model_dir}` (its model path) a value that starts with `-` or holds a control character, so the engine could read it as an option. | Rename the route or move the model; a deployment cannot add options to a custom engine's command. |
| 2 | `custom_credential_ref_missing` | A custom engine profile written by hand states no `security.credential_ref`, or a blank one. | Add `credential_ref: "secret://engine-key"` under the profile's `security` ([Custom engines](../operations/configuration.md#custom-engines)). |
| 2 | `declined` | The answer to the confirmation prompt was not `y` or `yes`. Nothing was changed. | Review the requested change, then run it again if intended. |
| 3 | `unauthorized` | The credentials were refused. | Check the admin token or the host's identity. |
| 3 | `unauthenticated` | The presented credential is missing or no longer accepted. | Recreate a desktop permission when using a grant; sign in again when using a browser session. |
| 4 | `insufficient_resources` | No host has the memory the deployment needs. The message names each host's limit, for example `host a needs 10.0 GiB of unified memory, 7.0 GiB free of its 15.0 GiB limit`. When the deployment needs more than a whole limit, so that it cannot start there even with nothing else running (a startup peak a first run measured can, for example host RAM on a discrete GPU), it says so and names the setting to raise, for example `host lab needs 26.3 GiB of system memory, above its whole 16.0 GiB limit (raise host.resource_policy.memory.system.managed_limit)`; when that is so on every host that refused it, the message does not suggest waiting or `--evict`. When part of the need is LMCache's, it says how much, for example `host spark needs 15.0 GiB of gpu0 memory (512 MiB of it for LMCache), above its whole 14.7 GiB limit (a card's limit is derived from the card and is not settable)`. When the memory is there but the room for KV cache kept in host RAM (an LMCache pool) is not, it says `host_kv` with the numbers and the setting to raise, for example `host spark: insufficient_capacity: host_kv (needs 20.0 GiB, limit 12.2 GiB; raise host.resource_policy.memory.system.host_kv_limit or lower lmcache_pool)`. | Stop or park another deployment, start with `--evict`, or lower the deployment's memory. Above a whole limit, raise the setting it names ([Standalone memory limits](../operations/configuration.md#standalone-memory-limits); on a machine of several, its document's `resource_policy.domains.<domain>.managed_limit`) or lower the deployment's memory; on standalone a card's limit is derived from the card and cannot be raised. For `host_kv`, raise the setting it names ([Standalone host-KV limit](../operations/configuration.md#standalone-host-kv-limit); on a machine of several, its document's `resource_policy.domains.<domain>.host_kv_limit`) or lower `lmcache_pool`. When the need includes LMCache's, `lmcache: off` on the deployment leaves it out. |
| 4 | `insufficient_device_memory` | The card cannot hold the model, or another program holds its memory now. On a machine with several GPUs the message names the `tensor_parallel` whose share would fit each card and how many GPUs that needs, or says that no number of the machine's GPUs fits and gives the share per GPU at that number. | Use a smaller or quantized checkpoint, a smaller KV cache, free the card, or spread the model with the `topology` the message names ([One model on several GPUs](deploy.md#one-model-on-several-gpus)). vLLM needs a card of about 10 GiB or more. |
| 4 | `insufficient_gpus` | No allowed machine has as many identical GPUs as `tensor_parallel`; the message names the number needed, each machine's count, and the `tensor_parallel` that would fit. | Lower `tensor_parallel`, use `topology: auto`, or place the model on a machine with more GPUs. |
| 4 | `device_unobserved` | `nvidia-smi` gave no fresh reading for that GPU, so nothing new starts on it. A standalone or host role also refuses to start with it when its stored policy or document declares a GPU and `nvidia-smi` gave no reading that shows one (it was not found, cannot be run, or failed for about 30 s): the stored policy and deployments are not changed. | Check that `nvidia-smi` works on that machine (as the service user), then retry; a unit restarts the role by itself ([A card that is not ready at boot](../operations/install.md#a-card-that-is-not-ready-at-boot)). |
| 4 | `rendezvous_ports_exhausted` | Every rendezvous port of the head machine's range is held by another group. | Stop a group on that machine, or widen `--rendezvous-ports`. |
| 4 | `rendezvous_port_in_use:<port>` | Another program holds the rendezvous port on the head machine. Keystone picks another port on the next start. | Retry; if it persists, find the program holding the port. |
| 4 | `service_port_in_use:<port>` | Another program holds the head's engine port, or a SGLang worker's local port. | Retry; if it persists, find the program holding the port. |
| 4 | `host_tuning_missing:<item>` | With `require_rdma: true`, a machine lacks `memlock` (unlimited locked memory) or `infiniband` (read-write `/dev/infiniband/uverbs*`). | Fix the item as root on that machine, or set `require_rdma: false`. |
| 5 | `unsupported` | The request is valid but this release cannot do it. | Read the message; it names the missing capability. |
| 5 | `store_from_newer_version` | The store is newer than this binary, or a stamp at least 59 lacks the released browser-auth lineage. A desktop preview that stamped its grants table 67 has no upgrade path, and a store at 68 must have the released grants table. | Run the newer binary or restore a pre-upgrade backup. For incompatible lineage, back up first and follow the message's cleanup/recreation instructions; never edit migration stamps. |
| 5 | `multi_gpu_unsupported` | The deployment names two or more GPUs without a `topology`, or asks for several GPUs on a machine with one unified-memory GPU (such as a GB10) or on an engine that runs on one GPU only (TensorFold, a custom engine). | Add `topology: {tensor_parallel: N}` with N the number of GPUs you named ([One model on several GPUs](deploy.md#one-model-on-several-gpus)); otherwise use one GPU, or several machines with `placement.hosts`. |
| 5 | `multi_gpu_mixed_devices` | The GPUs a deployment names differ in product or memory. | Name identical GPUs (`nvidia-smi -L` shows them). |
| 5 | `tensor_parallel_indivisible` | On vLLM or SGLang, `tensor_parallel` does not divide the model's attention heads; the message names the head count and the numbers that divide it. | Use one of the numbers the message names, or `topology: auto`. |
| 5 | `unsupported_gpu_topology` | The machine has both an integrated and a discrete GPU. | Not supported in this release. |
| 5 | `host_backed_unavailable` | `residency: host_backed` on unified memory. | Use `deep`, or leave `residency` out. |
| 5 | `engine_unavailable_in_release:tensorrt_llm` | The saved profile uses TensorRT-LLM, removed in 0.3.0. | Use `keystone engine remove <name>` for a registered profile, or remove an inline profile from the host document. Choose a supported profile for the deployment. |
| 5 | `capability_missing`, `capability_missing:deep_park` | `--deep-park enabled` on an engine that cannot park (TensorFold, llama.cpp, a custom engine), or a deployment asking such an engine to park (`residency: deep` or `host_backed`); on TensorFold's native line also `kv_cache_dtype` (its KV cache is BF16), `model.draft` or a `--drafter` argument (it drafts with the checkpoint's own MTP head). | Leave `--deep-park` out; use `residency: restart_only`; on TensorFold native, remove `kv_cache_dtype`, `model.draft` and `--drafter` (`--no-drafts` turns drafting off). |
| 5 | `group_shape_unsupported`, `group_shape_unsupported:<engine>` | More than one rank per machine in a group, `pipeline_parallel` above 1 on one machine, or a shape the engine cannot run (TensorFold 0.6 runs `tensor_parallel: 2` on exactly two machines, and TensorFold's native line serves no group, `group_shape_unsupported:tensorfold`; a custom engine, `group_shape_unsupported:custom`, runs on one machine only). | Use one machine per rank and a shape the engine supports ([Groups across machines](engines.md#groups-across-machines)); on one machine use `tensor_parallel` only; for a custom engine or TensorFold native, remove `topology` and use `instances` for more copies. |
| 5 | `group_instances_unsupported` | `instances` above 1 with a `topology` across machines. | Deploy one group per deployment. |
| 5 | `group_drift:<field>`, `tp_drift:<field>` | The engine changed a multi-machine or multi-GPU setting Keystone rendered (the field is named). | Report it; the engine build behaves differently from the one Keystone supports. |
| 5 | `host_capability_missing:engine_groups` | A machine runs a Keystone too old for groups. | Upgrade Keystone on that machine. |
| 5 | `host_capability_missing:local_tensor_parallel` | A deployment with a `topology` on one machine names a machine that runs a Keystone too old to run a model on several GPUs; nothing was sent to it. | Upgrade Keystone on that machine. |
| 5 | `capability_missing:decisions` | A deployment with `api: decisions` names an engine that cannot serve decision models: vLLM (any version: 0.32.0 answers Clef and Clef-Flash from their text output instead of their decision head), TensorFold, llama.cpp before 0.7.0, SGLang before 0.5.22, an installation whose registered build names no version, or a custom engine whose manifest says `api: chat`. | Use llama.cpp 0.7.0 or newer or SGLang 0.5.22 or newer, registered with `keystone engine add`, or a custom engine with `api: decisions` ([Decision models](deploy.md#decision-models)). |
| 5 | `capability_missing:chat` | A chat deployment (no `api`, or `api: chat`) names a custom engine whose manifest says `api: decisions`. | Add `api: decisions` to the deployment, or use a chat engine. |
| 5 | `host_capability_missing:decisions` | A machine runs a Keystone too old for decision models. | Upgrade Keystone on that machine. |
| 5 | `capability_missing:embeddings` | A deployment with `api: embeddings` names an engine that has no embeddings route (TensorFold), or a custom engine whose manifest names another `api`. | Use vLLM, SGLang or llama.cpp, or a custom engine with `api: embeddings`. |
| 5 | `host_capability_missing:embeddings` | A machine runs a Keystone too old for embedding models. | Upgrade Keystone on that machine. |
| 5 | `capability_missing:extractions` | An extraction deployment names a native engine, or a custom engine whose manifest declares another API. | Use a custom engine with `api: extractions` and declared `field_types`; no native engine is accepted. |
| 5 | `host_capability_missing:extractions` | A machine does not advertise support for extraction models; nothing was placed on it. | Upgrade Keystone on that machine; an extraction custom engine needs both `custom_engines` and `extractions`. |
| 5 | `capability_missing:videos` | A video deployment names a built-in native engine, or a custom engine whose manifest declares another API. | Use a custom engine with `api: videos`, declared `inputs` and a `health` path; built-in native engines are not accepted. |
| 5 | `host_capability_missing:videos_v1` | A machine does not advertise support for video custom engines; nothing was placed on it. | Upgrade Keystone on that machine; a video custom engine needs both `custom_engines` and `videos_v1`. |
| 5 | `host_capability_missing:custom_engines` | The deployment's engine is a custom engine and a machine it names runs a Keystone too old for custom engines. | Upgrade Keystone on that machine. |
| 5 | `host_capability_missing:tensorfold_native` | The deployment's engine profile is TensorFold's native line (`line: native`) and a machine it names runs a Keystone too old for it; nothing was sent to it. | Upgrade Keystone on that machine. |
| 5 | `host_capability_missing:cuda_graph_phases` | The deployment declares independent SGLang CUDA graph phases and a machine runs a Keystone too old for the object form; nothing was sent to it. | Upgrade Keystone on that machine, or use a scalar boolean policy. |
| 5 | `host_capability_missing:vllm_device_request_no_floor` | A newly derived discrete vLLM request has no 75% card floor, but a machine still derives the older floor; nothing was sent to it. | Upgrade Keystone on that machine. |
| 5 | `lmcache_unavailable:<reason>` | A deployment with `lmcache: required` cannot use LMCache, for the reason named after the colon ([LMCache](#lmcache) lists them). A reason known before anything starts (the machine's `lmcache: off`, the engine or its version, a missing or unsupported LMCache package, a `topology`, a parking residency not qualified, the deployment's own `--kv-transfer-config`) refuses it at deploy or start; one found when the launch runs (the launch-time check, the server's start, its listener check, the engine's start with LMCache) fails the launch, and nothing is left running. | Remove the reason ([LMCache](#lmcache) says how for each), or set `lmcache: auto`, which runs without LMCache where it cannot be used. |
| 5 | `retention_zero:lmcache` | `lmcache: required` beside `retention: zero`, the deployment's own or that of a machine it names. Zero retention never runs LMCache. | Drop `lmcache: required` or the deployment's `retention: zero`, or place it on a machine without `retention: zero`. |
| 5 | `retention_zero:compaction` | On TensorFold's native line, `--compact-at`, `--compact-keep` or `--compact-memory` in the deployment's or the engine's arguments, beside `retention: zero` (the deployment's own or that of a machine it names). | Remove the option, or run without `retention: zero` ([Data retention](../operations/data-retention.md)). |
| 5 | `retention_zero:engine_disk` | On TensorFold's native line, an option that writes request state to disk (`--record`, `--learn` and its `--learn-*` options, `--recall` and its `--recall-*` options) beside `retention: zero`. | Remove the option, or run without `retention: zero`. |
| 5 | `host_capability_missing:lmcache` | A deployment with `lmcache: required` names a machine that runs a Keystone too old for LMCache. | Upgrade Keystone on that machine, or set `lmcache: auto` (it then runs there without LMCache). |
| 5 | `host_capability_missing:retention` | A deployment with `retention: zero` names a machine that runs a Keystone too old to honour it. | Upgrade Keystone on that machine. |
| 6 | `unreconciled` | Keystone cannot yet tell what an engine is doing, so it will not act on it. | Wait for the host to reconnect, then retry. |
| 6 | `controller_owned` | `keystone start standalone` found a running role that already owns this state directory. The second role did not start, and a state directory that was already set up is left unchanged. Before 0.3.0 this was an internal error, exit 13. | Use the role that is running, or start the second one with another `--state-dir`. Never delete the lock file. [Preflight](#preflight-results) reports the same code for a state directory a running role holds. |
| 7 | `device_conflict` | Another deployment holds the GPU exclusively. | Stop that deployment or choose another device. |
| 8 | `category_limit` | A host limit on how many models of this kind may run was reached. | Stop one, or raise the limit in the host document. |
| 10 | `activation_timeout` | The engine did not become ready in time. | Check the engine log; for large models raise the deployment's `timeouts.initialize`, or pass `--initialize-timeout` to `keystone start deployment`. |
| 11 | `topology_unknown` | The host has not reported its GPUs yet. | Wait for the host to finish starting, then retry. |
| 12 | `no_safe_estimate` | Keystone cannot estimate the model's memory safely. | Declare the deployment's resources explicitly. |
| 13 | `internal` | An internal, storage or I/O failure, or a launch that failed (`operation_failed`). | Read the message, `keystone status deployment <name>` and the role's log. |
| 14 | `host_revoked` | The server revoked this host. The host exits and is not restarted. | Bring it back (see [Several machines](several-machines.md#take-a-machine-out)). |
| 15 | `host_ineligible` | No allowed host can take the deployment: drained, revoked, offline or too old. | Undrain, reconnect, upgrade or re-enroll the host the message names. |
| 16 | `engine_not_found` | The path holds no `vllm`, `sglang` or `tensorfold` package and is no `llama-server` or `tensorfold-native` binary; or, with `--custom`, the executable is missing or is not an executable file. | Name the environment, its `bin/vllm`, `bin/tensorfold` or `bin/python3`, a `llama-server` binary, its directory or its install prefix, or a TensorFold native release directory or its `bin/tensorfold-native`, or search with `keystone engine detect --path <dir>`; with `--custom`, name the program itself. |
| 17 | `engine_unsupported` | The package is not a supported engine; or `llama-server --version` printed no version line Keystone reads; or the machine has `/etc/llama.cpp/config.ini`, which llama-server would read as options; or a TensorFold native release changed after it was unpacked (a file listed in its `SHA256SUMS` is missing or different), or its `capabilities --json` document lacks a flag or variable Keystone renders; or a `bin/tensorfold` outside a Python environment. | Register a vLLM, SGLang, TensorFold or llama.cpp installation; for llama.cpp, remove `/etc/llama.cpp/config.ini`; for TensorFold native, unpack the release archive again and register its `tensorfold-native`. |
| 17 | `installation_unsupported:editable` | `keystone engine add` found SGLang installed in editable mode (`pip install -e`, as in the official `lmsysorg/sglang` image): its package is in a source checkout, reached only through a `.pth` file, and Keystone loads SGLang from the environment's `site-packages` without running `.pth` files. Nothing was written. | Reinstall SGLang without `-e` ([Install an engine](install-engines.md#sglang-100-or-0523)), then add it again. |
| 18 | `engine_version_failed` | The engine's version check failed or timed out, or TensorFold native's version line disagrees with its `VERSION` file; nothing was written. | Repair the installation until its version check succeeds, then add it again. |
| 19 | `profile_exists` | The engine profile name is taken. | Pass `--name`, or remove the existing profile first. |
| 20 | `profile_in_use` | Removing or replacing the engine would affect the deployments listed. | Stop them, or rerun with `--drain`. |
| 21 | `publish_rejected` | The server refused the updated engine list; the reason follows. | Fix what the reason names. |
| 22 | `agent_unreachable` | Keystone on this machine is running but did not answer an engine command. | Retry; if the message says the outcome is unknown, run `keystone engine list` first. |
| 23 | `not_interactive` | The command needs a terminal to select an installation or confirm a change. | Name the installation for engine add. For harness set-up, refresh or removal, review `--dry-run`; then pass `--yes`. |
| 24 | `profile_not_published` | No allowed host offers the engine profile the deployment names; nothing was stored. | Register the engine on a host with `keystone engine add <path> --name <profile>`, then deploy again. |
| 25 | `still_stopping` | A `start` came right after a `stop`, before the engine finished going away, or while Keystone was still confirming that a slow stop's engine exited; nothing was started. | Retry in a moment, or run `keystone start deployment <name> --wait`, which waits for the stop and then starts. |
| 26 | `toolchain_missing` | `keystone engine add` found a TensorFold installation, but `ninja`, `nvcc` or a C++ compiler is not on the engine's PATH (its `bin`, the CUDA toolkit's `bin`, then `/usr/local/bin`, `/usr/bin`, `/bin`). TensorFold builds CUDA kernels on its first start. Nothing was written. | Install what the message names into one of those directories, or set `CUDA_HOME` to a toolkit that has `nvcc`, then add the engine again. |
| 27 | `custom_manifest_invalid` | `keystone engine add --custom` could not use the manifest: it is unreadable, larger than 64 KiB, has an unknown field, uses an unknown placeholder or leaves out `{host}`, `{port}` or `{model_dir}`, puts a placeholder in `health` or `idle` or `{api_key}` outside `args` and `env`, has a `health` or `idle.url` that is not a path, or an `environment` that is not an absolute directory. Also a hand-written custom engine profile whose `manifest_digest` does not match. Nothing was written. | Fix what the message names ([The manifest](engines.md#the-manifest)), then add the engine again. |
| 28 | `preflight_unavailable` | The non-writing state preflight cannot determine startup acceptance in this environment or before store recovery. This new status does not reuse an existing exit-table number; 9 remains unused. | Leave registrations alone and follow the [supervisor action](../operations/install.md#exit-status-and-supervisor-action), rather than looping on unknown. |

Exit 2 is also the CLI's usage/input-error convention. A missing entity keeps
that exit; I use the closed JSON `code`, not the exit alone, to distinguish
`not_found` from wrong usage.


The systemd units restart Keystone when it fails, except on exits a restart cannot
fix: 2, 3 and 5, and 14 for a host.

An invalid server, host or standalone role setting reports `invalid_config`
and exits 2, whether it comes from YAML, `--set` or an environment override.
The message names the field, rejected value and allowed range or rule. For
example, `control.heartbeat_suspend_after: 1s` is outside the inclusive
range 2s to 120s. Fix the value and start the role again; restarting it
without a correction cannot help.

A single out-of-range role setting reports `invalid value`, not
`unsupported combination`, and its message has no `deploy:` prefix. A few
tracing settings (`observability.tracing.sample_ratio`,
`observability.timing_header`) still use the older wording for a single bad
value. Genuine
conflicting settings still report `unsupported combination`; genuine internal,
storage and I/O failures still report `internal` (exit 13). Invalid explicit
configuration fails rather than falling back to defaults. `keystone validate config`
uses the diagnostic codes `invalid_value` and `unsupported_combination`,
respectively; role starts use `invalid_config` for both.

A fresh operator start whose targeted instances are recorded as running is
refused with the closed `deployment_already_running` code (HTTP 409; CLI
exit 2), in text and JSON. Administrative `command_rejected` diagnostics carry
that code; grant JSON returns it directly. This request-side refusal does not
become the deployment's `last_problem`. I inspect status instead of starting again.
This records ownership evidence, not a new host-liveness check.
`runtime_retained` still means that ownership or cleanup cannot yet be
verified, not merely that a healthy engine is running.

If accepted creation outlives a failed activation, the deployment still
exists. Reusing its name reports `failed_deployment_name_held` (HTTP 409;
CLI `command_rejected`, exit 2), with the existing ID, revision and commands
to retry its start, replace its configuration or delete it with `--stop`.
Creation is not rolled back automatically. A normal name or route collision
remains `route_conflict`.

`stop deployment <name> --wait` exits 2 before submitting anything: stop is
asynchronous and cleanup on an unavailable host has no fixed completion
bound. Submit without `--wait`, then use `keystone status deployment <name>`
until every instance is stopped; a stop receipt is not proof of cleanup.

A group running across machines can also show these codes in
`keystone status deployment <name>` (the instance's `LAST ERROR` and the
member's row). They describe what happened to a running group; no command
exits with them:

- `group_member_failed`: a member exited or failed; its row shows `failed`.
  Keystone stops the whole group.
- `group_member_uncertain`: a member's machine cannot be reached. The member
  keeps its memory charged until that machine proves it gone.
- `group_wake_mismatch`: after a wake, the model answered a fixed prompt
  differently than before the park. Keystone stops the group.
- `group_stalled`: a request got no first token within
  `groups.stall_timeout` and a check through the head failed too. Keystone
  stops the group.
- `host_tuning_warning:<item>`: a machine's check found a gap (`compaction`,
  `memlock` or `infiniband`); the group still runs.

A deployment on one machine can show these codes the same way:

- `wake_mismatch`: after a wake, the model answered a fixed prompt
  differently than when it first became ready, so its weights did not come
  back intact. The wake fails and Keystone stops the instance;
  `keystone status deployment <name>` shows the code as its last error. The
  next request or `keystone start deployment <name>` loads it fresh.
  For an embedding model (`api: embeddings`) the same check runs after every
  wake and every restart: the fixed embedding must come back with the same
  length and within a small relative distance of the first answer
  ([Embedding models](deploy.md#embedding-models)).
- `wake_reload_failed` (vLLM): during a wake, the engine reported that
  reloading the model's weights failed. The wake fails and Keystone stops the
  instance, as for `wake_mismatch`; the next request or
  `keystone start deployment <name>` loads it fresh. The engine log
  ([engine logs](../operations/install.md#engine-logs-and-troubleshooting))
  has vLLM's reason.
- `wake_uncertain`: a wake did not finish within the deployment's wake
  window (`timeouts.wake`), or Keystone could not tell whether one of its steps
  took effect (the engine stopped answering, or did not answer the fixed
  prompt). The model is never served half-woken: Keystone stops the instance,
  keeping its memory charged until the engine is proven gone, and the next
  request loads it fresh. A wake that keeps timing out on a large model may
  need a longer `timeouts.wake` in the deployment (as in the
  [example deployment](../examples/deployment-single.yaml)).
- `kernel_build_timeout` (vLLM, SGLang, Python TensorFold): a startup
  bound expired with a compiler observed in the owned process group.
  This is not readiness or proof of compilation progress. The Initialize
  operation fails; a wake retains its existing `wake_uncertain` lifecycle
  state while cleanup is pending. Admission stays closed and memory remains
  charged until owned cleanup is proven. Once cleanup completes, run
  `keystone start deployment <name>` again; a future inference request can also
  trigger fresh activation under normal policy; each such retry on a shared
  host may release neighbours again to make room. There is no implicit relaunch
  of the failed operation, including no LMCache `auto` retry without its
  connector for this diagnostic. Check the engine log, compile-job count and
  cache permissions; set `timeouts.initialize` or `--initialize-timeout` for
  start, or `timeouts.wake` for wake, within the host request deadline.
  Keystone does not remove the engine's kernel cache. Finished units can be
  continued on the next start only when the engine cache is writable and
  persistent; an unfinished unit restarts. Ephemeral or read-only caches do
  not guarantee reuse. Initialize records the typed operation code; wake
  retains `wake_uncertain`. Its build-specific status/UI hint is exposed only
  while the wake is the latest operation; the owed Stop normally replaces it
  at once. The wake journal and owning-host log retain the observation.
  On an enrolled host, the typed reason cannot travel while the engine is alive,
  so the server shows a generic launch failure even though LMCache `auto`'s
  fallback is suppressed; the host's role log (`journalctl -u keystone-host -o cat`
  for the system service) says the start was building kernels. See
  [first-start estimates and observation limits](../operations/configuration.md#first-start-kernel-builds).
- `source_incomplete:config`, `source_incomplete:tokenizer`,
  `source_incomplete:draft_config` (vLLM, SGLang): the model's directory on
  the host (or its draft model's) has no config file, or no tokenizer file.
  Both engines start offline, so the missing file cannot be fetched; nothing
  starts. Add the file to the directory or to `model.source.huggingface.files`,
  deploy the model again and start it. The config and tokenizer codes are
  also given when a vLLM `--hf-config-path` or `--tokenizer` argument names a
  path on the host that is missing or holds no such file; correct that path.
  [What the source must hold](../operations/configuration.md#what-a-vllm-or-sglang-source-must-hold)
  lists the accepted file names.
- `engine_config_file` (llama.cpp): `/etc/llama.cpp/config.ini` exists on the
  machine, so llama-server would read options Keystone cannot check. Nothing
  starts until the file is removed.
- `effective_args_mismatch` (llama.cpp, TensorFold native): once started,
  llama-server reported a different slot count or window, or its `/metrics`
  or `/slots` page off, than Keystone started it with; or a TensorFold native
  engine's `/health` reported a `max_batch_size` other than the
  `--parallel` Keystone rendered. Keystone stops it. Report it: the build
  behaves differently from llama.cpp v0.6.0 or TensorFold 1.0.0.
- `tensorfold_listener_exposed` (TensorFold native): once the engine passed
  its check, or when Keystone checked it again later, its process listened on
  an address other than `127.0.0.1` or `::1`; the message names the address
  and port. Keystone stops the engine and the start fails. Report it: Keystone
  renders the engine's only listener, so this release opened one Keystone
  does not expect.
- `installation_unsupported:editable` (SGLang): the engine's SGLang is installed
  in editable mode, which Keystone cannot load (the row for exit 17 above).
  Standalone refuses the start before anything runs, whatever the profile's
  `installation_drift` says; this also covers `--sglang-bin` and `local_engine`.
  An enrolled host refuses it too when the server accepts this code (0.2.0);
  toward a 0.1.x server it starts the engine, which fails `engine_import_failed`,
  and keeps the control session up. Reinstall SGLang without `-e`.
- `engine_import_failed` (SGLang): the engine exited before readiness because
  Keystone's interpreter could not import SGLang from the environment's
  `site-packages`: an editable install on an enrolled host toward a 0.1.x
  server, or a module SGLang imports that is missing or broken. The last line
  of the engine log is `sglang_startup_failed: engine_import_failed` with what
  to check; Keystone prints no more of the error, since it can quote paths.
  Reinstall an editable SGLang without `-e`; otherwise check that the environment's
  `bin/python3 -c "import sglang.srt.entrypoints.http_server"` succeeds,
  repair what it names, and start again.
- `kv_cache_below_one_context` (vLLM): `engine_config.memory.kv_cache` cannot
  hold one request of the declared `engine_config.context_length`. vLLM
  refuses to start then. On standalone, Keystone refuses the start before the
  engine runs when it can compute the model's KV cache exactly from its
  `config.json` (a listed dense family such as Llama, Mistral or Qwen3 on one
  GPU, with no sliding-window, hybrid or latent attention, and a known KV
  dtype). The message gives the size one context needs, for example
  `kv_cache_below_one_context: one 32768-token context of this model needs 4.5 GiB of KV cache, and engine_config.memory.kv_cache grants 4.0 GiB; raise engine_config.memory.kv_cache to at least 4608MiB or lower engine_config.context_length`.
  Otherwise, and on a GPU machine of several, the engine's own refusal ends
  the start, and the failure quotes vLLM's sizes:
  `the engine exited before readiness; kv_cache_below_one_context: 4.5 GiB KV cache is needed, which is larger than the available KV cache memory (3.99 GiB); raise engine_config.memory.kv_cache or lower context_length`.
  Raise `kv_cache` (and `memory.request` with it, if you declared one) or
  lower `context_length`, apply the deployment again and start it. Leaving
  `context_length` out lets Keystone fit it to the grant.
- `custom_listener_exposed` (custom engine): once the engine passed its
  check, one of its processes listened on an address other than `127.0.0.1`
  or `::1`; the message names the address and port. Keystone stops the engine
  and the start fails. Make the manifest's `args` bind the engine to
  `"{host}"` ([The listener check](engines.md#the-listener-check)).
- `engine_listener_exposed` (a model on several GPUs): once the engine was ready, or when Keystone checked it again
  later, one of its processes listened on an address other than `127.0.0.1`
  or `::1`; the message names the process, the address and the port. Keystone
  stops the engine and the start fails. Report it: the engine build opened a
  listener Keystone does not expect.
- `tp_rank_unobserved` (a model on several GPUs): the engine did not show one
  process of its own on each of its GPUs within the start window
  (`timeouts.initialize`). The start fails and nothing is served half-started.
- `engine_rank_exited` (a model on several GPUs): one of the engine's rank
  processes exited; the message names the rank and its GPU. Keystone stops the
  whole model, which reads `failed`, and keeps every GPU charged until all its
  processes are gone. The next request or `keystone start deployment <name>`
  starts it on all its GPUs again.
- `tp_stalled` (a model on several GPUs): a request got no first output within
  `groups.stall_timeout` (120 s) and a check request failed too, which is what
  a rank stuck between the GPUs looks like. Keystone stops the model.

The inference endpoint answers HTTP errors with a JSON body holding `code` and
`message` ([Make a request](requests.md); waiting errors are listed under
[Errors while waiting](parking.md#errors-while-waiting)).

- `engine_error` (502): the engine answered the request with an error, for
  example llama.cpp refusing an input longer than its batch; the message is
  the engine's and `retryable` is `false`. On a stream it arrives as an error
  event. The request is not sent to another instance, and it counts against
  the model's configured running-request bound until the engine reports it is idle.
- `engine_error` (500) with the message `backend completion unverified`:
  Keystone could not tell what the engine did with the request (the connection
  failed, or the answer was cut short or unreadable). The request stays
  counted until Keystone has evidence that it ended, so many of these in a row
  can fill the model's running requests (`429 queue_full`). Requests cut
  before the engine answered them fill those places the same way until the
  engine's next stop; when they alone fill the configured bound, Keystone restarts the
  instance instead ([When a request is cut short](requests.md#when-a-request-is-cut-short)),
  but not while an unverified request is among them.
  An embedding answer that fails Keystone's checks after part of it was sent
  does not end with this error: you get HTTP 200 and an incomplete JSON body
  that no JSON parser accepts ([The answer arrives as it is made](requests.md#the-answer-arrives-as-it-is-made)).
  On a stream that had sent no output yet, this arrives as an error event
  with the same code and message and `retryable: false`; such a stream
  never just ends without an event.
- `deadline_exceeded` (504, `retryable: false`): the request reached an
  engine but its first chat output, complete decision or extraction answer,
  or first embedding bytes missed the request deadline. The timer includes
  waiting and activation. This is a known timeout, not proof the engine did
  no work or stopped: the request is never replayed, and its cancellation
  keeps the same memory charge until settled. An embedding answer is still
  read to its end. A chat stream already has HTTP 200 headers, so it carries
  the same code in an SSE error event instead and ends without `[DONE]`.
  The engine's work is being cancelled or settled; retrying immediately may
  queue behind it. Disable automatic SDK and proxy retries for this answer.
  No `Retry-After` header is sent. This differs from a management deadline,
  where the same idempotency key can retrieve the change's result.
  This differs from deadlines before forwarding: waiting for a slot remains
  `429 queue_full`, and waiting for activation remains `503 unavailable`,
  both retryable ([When a request is cut short](requests.md#when-a-request-is-cut-short)).
  On an enrolled host, ingress also bounds the engine response head at 900
  seconds. If that expires first, before client headers the router reports
  500 `engine_error` (`backend completion unverified`) with uncertain work,
  even when the configured request deadline is longer. An already-open
  chat stream carries `engine_error` in an SSE event instead.
- `unavailable` (503, `retryable: true`): among other causes, a serving
  host's ingress was already forwarding as many requests as it allows (64)
  and refused this one before it reached the engine. Keystone first tries
  another instance of the model; this answer means none could take it. On a
  stream it arrives as an error event.

For decision models:

- `api_mismatch` (400): the request went to the endpoint the model does not
  answer: a chat model asked on `POST /v1/systemone`, or a decision model
  (`api: decisions`) asked on `POST /v1/chat/completions`. The message names
  the endpoint to use; nothing was woken or sent. `GET /v1/models` shows each
  model's API under `keystone.api`
  ([Decision requests](requests.md#decision-requests)).
- `invalid_request` (400) on `POST /v1/systemone`: the body is outside the
  decision request's fields or shapes; the message says which.
- `engine_rejected` (400, 413 or 422): the engine refused the request as
  invalid, for example a `choice` question without options; the message is
  the engine's. Some custom engines answer every failure this way, an engine
  failure included: when a request you believe valid is rejected, read the
  instance's engine log ([Example: basal decision models](engines.md#example-basal-decision-models)).

For extraction models ([Extraction requests](requests.md#extraction-requests)):

On `/v1/systemone`, lookup precedes contract validation: an unknown model is
`unknown_model` before a malformed contract, for decisions too. The router
then checks API mismatch and body shape before waiting or activation.

- `api_mismatch` (400) also covers the wrong System One shape: `questions`
  sent to an extraction deployment, or `fields` sent to a decision deployment,
  whatever its value, including null. A body carrying both keys is refused too.
  An extraction deployment asked on chat completions or embeddings is refused
  with the same code, naming `POST /v1/systemone`. Nothing waits or wakes.
- `invalid_request` (400): a member outside the closed extraction contract,
  or a setting with an invalid shape or value. The message names the member,
  or field and setting. A known setting is accepted on every field type;
  cross-setting semantics are the engine's to judge.
- `field_type_unsupported` (400): a field's type is absent from the frozen
  custom profile's `field_types`. The message names the field and type;
  nothing waits or wakes.
- `input_unsupported` (400): the request uses a source kind absent from the
  frozen custom profile's effective `inputs`. The message names `text`, `image`
  or `pdf`; nothing waits or wakes. Non-empty `state` counts as text except a
  PDF asset key, non-empty `images` counts as image, and a PDF asset counts as
  PDF. Empty media does not require an input capability.
- `engine_rejected`: an engine 400, 413 or 422 with a complete JSON body,
  including the engine's own limits or setting semantics. Apart from PDF
  source-text and span evidence, Keystone does not judge individual answers on
  the request path. Responses above 16 MiB are
  uncertain, never replayed and held until verified stop; host ingress
  refuses request bodies above 8 MiB with HTTP 400.

For embedding models:

- `api_mismatch` (400): a chat or decision model asked on
  `POST /v1/embeddings`, or an embedding model (`api: embeddings`) asked on
  `POST /v1/chat/completions` or `POST /v1/systemone`. Nothing was woken or
  sent; the message names the endpoint to use, for example `model my-embedder
  serves the embeddings API, which /v1/chat/completions does not answer; send
  its requests to POST /v1/embeddings`
  ([Embedding requests](requests.md#embedding-requests)).
- `invalid_request` (400) on `POST /v1/embeddings`: the body is outside the
  embedding request's fields or shapes. The message is
  ``embeddings request field `<name>` is not accepted`` for a field such as
  `stream` or `cache_salt`, or `malformed embeddings request: <what>` for a
  bad shape (an empty input, more than 2048 inputs, mixed or out-of-range
  token IDs, an `encoding_format` other than `float` or `base64`). On
  llama.cpp, `dimensions must be <N>: llama.cpp returns full vectors of the
  model's native dimension` refuses a `dimensions` other than the model's own.
- `engine_rejected` (400, 413 or 422): the engine supplied a client rejection;
  its status and message are preserved. The captured SGLang 0.5.23 example
  refused 8193 tokens against an 8192-token context. Shorten over-long input.
  llama.cpp 1.1.0+1715275 reports input over its physical batch as HTTP 500,
  for example "input (513 tokens) is too large to process. increase the
  physical batch size (current batch size: 512)". From 0.3.0 Keystone answers
  that exact refusal on `POST /v1/embeddings` as `engine_rejected` with HTTP
  400 and the engine's message; 0.2.x answered it as HTTP 502 `engine_error`.
  Shorten the input rather than retry
  ([issue 350](https://github.com/shardiolabs/keystone/issues/350)).
- `engine_error` (502): any other complete error answer from the engine (an
  HTTP 500 with another message, or another 5xx except 503) stays a server
  error, with the engine's message and `retryable: false`.

## Desktop grants and lifecycle

For [desktop integrations](desktop.md), I read the closed `code` and show its
fixed public reason/action pair, never raw diagnostic messages or details.
Unknown codes use: "The model could not complete the action." / "Open the full
UI to review the failure before trying again."

| Code | What it means | What I do |
|---|---|---|
| `desktop_scope_refused` (HTTP 403) | This desktop authorization does not allow that action. The same answer covers unknown routes, without revealing whether they exist. | Ask the role owner for the required scope, or open the full UI. Delete needs `manage`; `read` and `operate` cannot delete. |
| `desktop_action_limit` (HTTP 429, retryable) | Too many actions from this desktop permission this week. | Wait for the desktop action limit to reset, or open the full UI. |
| `desktop_grant_limit` (HTTP 409) | All 16 desktop authorizations are in use. | Revoke an authorization I no longer use, then issue again. |
| `desktop_grant_name_taken` (HTTP 409) | A desktop permission with this name already exists. | Choose another name, or revoke the existing permission before creating it again. |
| `desktop_storage_unsafe` (CLI) | The desktop credential cannot be stored or read safely here. | Use a desktop-user-owned 0700 parent and 0600 regular single-link token file, without symlinks; issuance needs a fresh file. |
| `unauthenticated` (HTTP 401; CLI exit 3) | This desktop permission is missing, revoked or unreadable. | Create the desktop permission again and save it in a private file. A grant does not become valid by signing in to a browser. |
| `queue_full` (HTTP 429) | A concurrency budget is full or failed authentication is throttled. A grant can also exceed eight status reads per rolling second, or 64 action requests, eight audit attempts, or eight event-stream opens per rolling minute. | Respect `Retry-After` and share one watcher. One grant's rate limit does not throttle other grants or admin callers. Failed-token polling does not lock out valid grants. |
| `delete_requires_cleanup` (HTTP 409) | The model is still running or still being stopped. | Stop the model, or use Stop and delete, and wait until it shows stopped. |
| `runtime_retained` | The model's engine is still being cleaned up. | Wait until the model shows stopped, then try again. |
| `lifecycle_conflict` | The model's current state does not allow that action. | Wait for the model to settle, then try again. |
| `reconciliation_required` | Keystone is still checking what is running. | Wait a moment and try again. |
| `management_unavailable` | Keystone could not be reached. | Check that the selected role is running, then retry. |

CLI `queue_full` and `desktop_action_limit` errors include optional
`retry_after_ms` when a valid server `Retry-After` is available. It is a minimum
delay in milliseconds, not a timestamp. An authentication-ending watch emits
its closed record and exits 3 rather than reporting success.

A grant has no expiry or automatic renewal; it stays valid until revoked or
invalidated by admin rotation on restart or fresh role state. I keep the token
file across a temporary disconnect.
Restoring a pre-revocation backup with the same administrator credential can
restore grants. I rotate it and restart the role after restoration, before
exposing the management listener. Ordinary revocation still refuses the token.

Each live grant has 2,000 audit attempts per rolling seven days, reserving up to
4,000 requested/outcome rows. Weekly exhaustion is `desktop_action_limit`.
Monotonic bounded budgets reset on role restart/reissue; grants cannot do either.
Status has two concurrency permits, event polling six separate read permits,
streams four overall/two per grant and commands one shared slot acquired after
bounded body reading. Admin/session capacity is separate.
Body readers allow one per grant and four overall, separate from the command slot.

Grant-mode `delete deployment <id> --stop` waits at most 30 seconds on cached
desktop status. `cleanup: "pending"` is a result, not proof of deletion or a
new refusal code: the deployment stays in place when the client cannot confirm
Stopped with no open operation, including an offline host or lost connection.
A completed Stop-then-Delete uses two of the eight per-minute audit attempts;
pending cleanup after Stop uses one. The limit is unchanged.
I check status and repeat the command later. The server's cleanup check is
unchanged. Grants MUST omit `deadline_ms`; explicit values are refused. The
server privately derives the normal window. Admin/session require a deadline.

## Resource-control validation

An out-of-range resource control reports `invalid_config` (exit 2), with
`invalid value` at the exact field path, the given value and the allowed
inclusive range. Durations are shown in milliseconds and memory in bytes.
For example, `resource_policy.queue.request_deadline: 43200s` reports:

```text
invalid value at `resource_policy.queue.request_deadline`: given 43200000 ms; allowed range: 1 to 3600000 ms
```

When two controls disagree, `unsupported combination` names the related field and its value:
`queue.max_pending_per_deployment` cannot exceed `queue.max_pending_total`,
and `queue.admission_window` cannot exceed `queue.request_deadline`.
An exclusive host also cannot give a device shared access. Fix the named
setting using the [resource-control ranges](../operations/configuration.md#resource-control-ranges);
these diagnostics do not raise any limit.

Memory quantities must resolve to an integral number of bytes. `7.5GiB`
is valid; `7.6GiB` is not. The diagnostic suggests `7782MiB`, rounded down
as an alternative, not an exact conversion. Keystone never silently rounds
an allocation.

## LMCache

`keystone status deployment <name>` shows `LMCache   off: <why>` for an
instance that runs without LMCache, with the reason in the JSON view, and the
event `lmcache_off` (on `/management/v1/events`) records the instance, its
launch and the reason once per launch. A deployment with `lmcache: auto` (the
default) then runs as without LMCache; one with `lmcache: required` is refused
or its launch fails with `lmcache_unavailable:<reason>` (exit 5). The reasons:

- `disabled`: the deployment states `lmcache: off`.
- `host_kv_room`: the deployment's automatic pool found less than 1 GiB of
  host-KV room left on the machine (the pools of the models already running
  hold the rest of its `host_kv_limit`); the model runs without LMCache.
  Raise `host_kv_limit`, or stop another model, and start it again.
- `host_off`: the machine sets `lmcache: off`. Use another machine, or set it
  back to `auto` there.
- `retention_zero`: the deployment or the machine sets `retention: zero`
  (`retention_zero:lmcache` under `required`).
- `host_capability_missing`: the machine runs a Keystone too old for LMCache,
  or, for a parking deployment, too old for engine-driven transfer
  (`host_capability_missing:lmcache` under `required`). Upgrade it.
- `engine_unsupported`: llama.cpp, TensorFold or a custom engine, which have
  no LMCache integration. Use vLLM or SGLang. On SGLang, also a decision
  deployment (`api: decisions`) or one whose arguments state
  `--disable-radix-cache`: SGLang fails with LMCache while its radix cache is
  disabled ([sgl-project/sglang#45929](https://github.com/sgl-project/sglang/issues/45929)),
  so these run without it until a release with the fix is qualified.
- `engine_version_unsupported`: vLLM before 0.32.0 or SGLang before 0.5.22.
  Register a newer engine.
- `not_installed`: the engine's environment holds no LMCache. Install
  LMCache 0.5.6 there and register the engine again with `keystone engine add`.
- `not_registered`: LMCache was installed after the engine was registered.
  Register the engine again.
- `version_unsupported`: LMCache below 0.5.6, or outside the 0.5.x and 0.6.x
  lines. Install 0.5.6 or a later 0.5.x or 0.6.x release and register the
  engine again.
- `check_failed`: the launch-time check of the LMCache installation found
  something missing; the detail names it. Reinstall LMCache in the engine's
  environment and register the engine again.
- `group_unsupported`: the deployment has a `topology` across machines; a
  group does not use LMCache.
- `multi_gpu_unqualified`: the model runs on several GPUs of one machine
  under `lmcache: auto`; LMCache is not yet certified there. With `lmcache:
  required` it runs uncertified instead.
- `park_unqualified`: the deployment parks with `residency: deep` (or
  `host_backed` on a discrete GPU) under `lmcache: auto` on an engine
  version, model type and GPU outside the certified table. It keeps parking
  without LMCache; with `lmcache: required` it runs LMCache uncertified.
- `kv_transfer_config_set`: the deployment passes its own
  `--kv-transfer-config`; the engine takes one connector. Remove it to use
  LMCache.
- `server_start_failed`: the LMCache server did not answer within its start
  bound; the engine started without it. Read the engine log.
- `listener_exposed`: the LMCache server listened on an address other than
  `127.0.0.1` or `::1`; Keystone stopped it and the engine started without it.
- `engine_start_failed`: the engine did not start with LMCache; Keystone
  started it once more without LMCache, and later launches of the same
  revision on the same engine skip LMCache. The detail holds the end of the
  engine log.
- `embeddings_unsupported`: the deployment serves embeddings (`api:
  embeddings`), which never run LMCache. Set `lmcache: auto` or leave it out.

The event `lmcache_server_exited` records that an instance's LMCache server
exited while its engine served. The instance fails, Keystone stops its engine
and recovers it with a new server, whose cache starts empty.

The event `lmcache_pool_short` records, once per launch, an automatic pool
that keeps fewer tokens than one full context of the model after LMCache's
eviction, or that was shrunk to the host-KV room left; its detail is the
warning `deploy` and status show, for example "the LMCache pool (12 GiB)
keeps about 55,900 tokens after eviction; one full context of 65,536 tokens
needs 15 GiB: raise host_kv_limit or set lmcache_pool". The model runs.

The event `lmcache_uncertified` records, once per launch, a deployment with
`lmcache: required` that runs LMCache outside the certified table, or on
several GPUs of one machine. It is a custom setup no live run has
certified, not an error; status shows "LMCache on (uncertified: ...)" with
a failure recorded for that combination, if any.

LMCache settings a deployment or a machine cannot state are refused
`invalid_config` (exit 2): an `lmcache_pool` that is neither `auto` nor a
whole number of GiB of at least 1 GiB, or a stated size beside
`lmcache: off`; an LMCache `--kv-transfer-config`, `--enable-lmcache` or
`--lmcache-*` in `extra_args` (Keystone renders these itself); on a machine,
`retention: zero` with `engine_logs: files`, or an `lmcache` other than
`auto` or `off`.

A model with a stated `lmcache_pool` that does not fit the machine's host-KV
limit, with the pools of the models already running there, is not started:
the start exits 4 (`insufficient_resources`) and the message says `host_kv`,
what the model needs, what other models already hold there, the limit and the
setting to raise, for example
`host_kv (needs 20.0 GiB, limit 12.2 GiB; raise host.resource_policy.memory.system.host_kv_limit or lower lmcache_pool)`.
On a machine of several it names that machine's
`resource_policy.domains.<domain>.host_kv_limit` instead. A second copy of a
model (`instances`) that waits for that room shows the same words in its
`LAST ERROR`. An automatic pool (`lmcache_pool: auto`, the default) is never
refused this way: it shrinks to the room left, or the model runs without
LMCache (`host_kv_room`).

## Embedding models

A deployment with `api: embeddings` ([Embedding models](deploy.md#embedding-models))
is refused when it asks for something an embedding model cannot do in this
release. The message is the one shown here:

- On TensorFold, exit 5, `capability_missing:embeddings`:
  "<engine> has no embeddings route to forward to; serve embedding models
  on vLLM, SGLang, llama.cpp or a custom engine".
- With `residency: deep` on llama.cpp or a custom engine, exit 5,
  `capability_missing:deep_park`: "an embeddings deployment on <engine> does
  not park in this version, so residency `deep` is refused; declare
  `restart_only` or leave it out".
- With a `topology`, `invalid_config` (exit 2): "an embeddings deployment runs
  on one GPU of one machine in this version; remove `topology`".
- With `residency: host_backed`, `invalid_config` (exit 2): "an embeddings
  deployment parks `deep` or restarts in this version, so residency
  `host_backed` is refused; declare `deep` or `restart_only`, or leave it
  out".
- With `--pooling none` in a llama.cpp deployment's `extra_args`,
  `invalid_config` (exit 2): "option `--pooling` is `none`, and llama.cpp
  serves no embeddings without pooling; pick another pooling or leave it out
  (the model's own is used)"
  ([Embedding models on each engine](engines.md#embedding-models)).
- `invalid_config` (exit 2) at `engine_config.memory.kv_cache`: a derived KV
  remainder is not positive. Embeddings still use chat sizing in 0.2.0.
  For a small unified-memory model, the request must exceed its weights
  plus 8 GiB; exactly 256 MiB of weights need at least 8.25 GiB plus one
  byte to pass this check. A near-zero remainder is not a usable cache;
  llama.cpp also needs room for the fixed cache for its context and slots.
  See [memory sizing](deploy.md#memory-for-an-embedding-model)
  ([issue 349](https://github.com/shardiolabs/keystone/issues/349)).

## Tracing

`keystone status deployment <name>` shows `engine tracing: off (<reason>)` for
an instance whose engine runs without its own spans (`engine_tracing` with
`state: off` and `reason` in JSON). It is a status, not an error: the model
serves, and Keystone's own spans are recorded as usual. The reasons
([Engine tracing](engines.md#engine-tracing)):

- `host_off`: the machine's `observability.tracing.engines` is `off` (the
  default) or it names no endpoint.
- `engine_unsupported`: llama.cpp, TensorFold, a custom engine, vLLM before
  0.31.0 or SGLang before 0.5.22.
- `group`: the model runs across machines.
- `retention_zero`: the deployment or the machine sets `retention: zero`.
- `not_installed`: the engine's environment lacks the OpenTelemetry packages a
  traced engine imports. Install them there (for SGLang, its `tracing` extra).

An engine tracing option in `extra_args` or a profile's arguments is refused
with ``reserved option `<option>` is rendered by keystone and cannot be
passed``, whatever the host approves: vLLM `--otlp-traces-endpoint` and
`--collect-detailed-traces`, SGLang `--enable-trace`,
`--otlp-traces-endpoint`, `--otlp-service-name` and `--trace-modules`, in
every spelling. A deployment that relied on an approved
`--otlp-traces-endpoint` before this release is refused the same way: remove
it and set `observability.tracing.engines: on` on the host.

These tracing settings refuse the role's start, with a message naming the
field ([Tracing](../operations/configuration.md#tracing)):

- a field `observability.tracing` does not take (a standalone
  `host.observability.tracing` takes only `engines`);
- an `endpoint` that is not an `http://` or `https://` URL naming a host, or
  one with a user or password in it;
- a relative `headers_file`, or one without an `endpoint`;
- a `headers_file` that cannot be opened, is a symbolic link or not a regular
  file, is owned by another user, has group or other permissions, is larger
  than 64 KiB, or has a line that is not `Name: value` (the message gives the
  line number, never its text);
- a `sample_ratio` that is not a number from 0.0 to 1.0;
- a `caller_context` other than `parent`, `link` or `ignore`;
- an `engines` other than `off` or `on`, or `engines: on` without an endpoint
  on loopback (`localhost`, `127.0.0.0/8` or `::1`).

`tracing: on → <endpoint>, spans dropped <n>, last export error: <error>`
in `keystone status deployment <name>` means the collector could not take everything. Requests
are not affected. Check that the collector runs and that the endpoint and
`headers_file` are right; the role log has a notice at most once a minute.

## Troubleshooting

**A model does not start.** `keystone status deployment <name>` shows it in
`LAST OPERATION`, for example `initialize failed (launch_failed)`, and the
instance's `LAST ERROR` column gives the reason, for example
`launch_failed: launch failed: engine launch failed: the engine exited before readiness`.
Each launch writes
`~/.local/state/keystone/logs/<deployment id>/<launch id>.log` (under the host's
state directory on a GPU machine of several). It holds the engine's own output
at its default level, with keys and other credentials replaced by `<redacted>`
and no prompts, and the management API returns its end
(`GET /management/v1/deployments/<id>/engine-log`,
[engine logs](../operations/install.md#engine-logs-and-troubleshooting)).

**A model stays queued.** `status deployment` shows why under its table, for
example `Waiting     initialize pending: gave up: resource or evidence check failed: insufficient_memory: needs 109.0 GiB of system memory, 118.0 GiB available and a 11.0 GiB free reserve to keep, 2.0 GiB short`:
the machine does not have that much memory available now (on a GPU,
`insufficient_device_memory`). Stop or park another model, free the memory from
other programs, or lower the managed limit or free reserve
([memory limits](../operations/configuration.md#standalone-memory-limits)).
`start --wait` ends with `insufficient_resources` (exit 4).

**The checkpoint could not be measured.** `status deployment` shows
`Checkpoint  could not be measured (<reason>)` and `start --wait` stops at once.
`invalid_root`: the model path is not a directory Keystone can read, or it sits in
a directory other users can write. `unsafe_file`: a link leaves the model's
directory (or its Hugging Face cache). Fix the path or the permissions and
deploy again.

**A launch refused `checkpoint_mismatch`.** The checkpoint's digest is not the
one the deployment declares in `model.content_fingerprint`, or the one Keystone
recorded. A `sha256:` value with 64 hex digits there is Keystone's checkpoint
digest, taken over every file under the model directory, not the hash of a
weight file. `keystone status deployment <name>` shows the declared and measured
digests; set the field to the measured one, or leave it out and Keystone
measures it. If the files changed on the host, restore them or deploy again.

**A start refused `checkpoint_unusable` (exit 2).** The checkpoint measured to
its digest, but the deployment's memory does not resolve with the weights it
measured, for example a `memory.request` too small to leave a KV cache once
the weights are counted. The message, and `Checkpoint  unusable` under
`keystone status deployment <name>`, give the reason. Deploy a corrected
configuration (a larger `memory.request`, a smaller `kv_cache` or
`context_length`, or no `memory.request` so Keystone sizes it). A card too
small for the weights is refused `insufficient_device_memory` (exit 4)
instead.

**A launch refused `port_conflict`.** Another program listens on the engine port
Keystone leased. Start again (the next start takes a free port), or give Keystone
another range with `--engine-ports`.

**The installer refused with a glibc message, or `keystone` prints ``version
`GLIBC_<n>' not found``.** The machine's C library is older than the release
binary needs, or is not glibc. From 0.3.0 the binaries are built for glibc
2.35 or newer, so use a system with at least that, such as Ubuntu 22.04 or
Debian 12 ([Install](install.md#requirements)); there is no static build.
The installer compares the machine with the exact values the archive's
`BUILDINFO` records
([the installer's C library check](installer.md#the-c-library-check)).
0.2.x archives were built for glibc 2.39 (Ubuntu 24.04, Debian 13). With one
of those, a line ``weak version `GLIBC_2.39' not found`` on every run means
the x86-64 binary starts on your glibc 2.34 to 2.38 but is not supported
there; the ARM64 binary does not start below 2.39. Installing 0.3.0 removes
that limit on a system with glibc 2.35 or newer.

**SGLang: a permissions warning in the engine log.** Keystone checks that the SGLang
library it uses to park and wake is not writable by other users. When the
check cannot prove that (for example, a group-writable environment on a
machine whose groups come from a directory service), Keystone parks anyway and
writes one warning to the engine log:
`{"event":"keystone_saver_library_permissions","problem":"group_undetermined","action":"warned"}`.
To clear it, remove group and
other write permission from the engine's environment
(`chmod -R go-w <environment>`).

**Requests answer `401`.** The request has no API key or the wrong one. Read
it again from the credentials file ([Make a request](requests.md#the-api-key)).

**A request answers `activation_failed`.** The model could not start; see the
first item. Each new request tries a fresh start.

**After upgrading, a model is stopped.** On a discrete card, the first start
of 0.1.0 stops the engines an earlier release started and re-sizes their
deployments; the next request starts each again
([Install](install.md#upgrade)).

## Preflight results

I use `keystone preflight --state-dir /home/me/.local/state/keystone --role standalone`
before a supervisor prepares state, with `--json` for machine-readable output.
It does not start a role, reserve ownership, recover SQLite or authorize models.
The [installation guide](../operations/install.md#non-writing-state-preflight-for-a-supervisor)
describes the non-writing checks and their instant-of-check guarantee.

| Exit | Preflight code | Meaning and next step |
|---|---|---|
| 0 | `store_new`, `store_compatible`, `store_upgrade_needed` | The inspected startup checks passed. An older store reports the pending migration count; no migration ran. This is only a snapshot. |
| 2 | `invalid_config` | I fix the named document/path rule. Server also retains startup's existing `invalid_config` mapping for other controller-state faults; standalone reports store faults as `internal`/13. Missing directories and planned repairs are never performed by preflight. |
| 5 | `store_from_newer_version` | Follow the newer-store or incompatible-lineage explanation above. |
| 6 | `controller_owned` | `/proc/locks` positively identifies a held flock. I stop or coordinate with its owner; I never unlink the lock. |
| 6 | `ownership_changed`, `inspection_changed`, `inspection_not_quiescent` | Ownership, database, sidecar or directory custody changed, or ownership was held. I coordinate with the owner and retry a stable stopped snapshot. |
| 28 | `ownership_visibility_restricted`, `ownership_unavailable` | Kernel visibility is incomplete, inaccessible or ambiguous, including a matching Btrfs inode across subvolumes. No record is not proof of no owner. Retrying unchanged conditions does not resolve this. |
| 28 | `inspection_requires_recovery` | A stable nonempty WAL or rollback journal requires normal startup recovery; preflight neither recovers nor ignores it. |
| 28 | `inspection_unavailable`, `inspection_inaccessible`, `inspection_document_link` | The filesystem, no-follow kernel boundary or file access cannot support this inspection. A role-document link is named as a link, not a no-atime failure. |
| 28 | `registration_presence_unknown` | A relevant registration path cannot be inspected safely; its would-copy decision is unknown. |
| 13 | `internal` | Verdict `refused` predicts a startup store failure, including invalid SQLite; verdict `failed` means an unexpected I/O/internal failure occurred inside preflight. I investigate the named path and cause, without treating an inspection failure as a startup prediction. |
| 0 | `inspection_atime_may_change` | A readable non-owned file required an ordinary read-only fallback. Its exact path is listed in `access.atime_may_have_changed`; only access time is excluded from the no-modification guarantee there. |

Exit 28 emits top-level `code: preflight_unavailable`, distinct from retry
status 6; the checks retain the specific unavailable cause. I follow the
[supervisor action](../operations/install.md#exit-status-and-supervisor-action)
for environments where a determinate preflight result is unreachable: I
leave registrations alone, start normally under my outer lock, and read
startup's result instead of looping on unknown.

Later phases can remain unobserved after an earlier startup refusal. For
independent failures observed together the precedence is **13, then 5, 2, 6,
28**. A clean result predicts neither migration success nor disk capacity,
credentials, `host_name_changed`, engine/hardware readiness, profile
acceptance or admission. Startup must recheck; this command never reserves
ownership.

## Engine installation

Installation errors retain the server code in the message. Inspect the same
operation after an uncertain reply; a new preview is not a build retry.
Installation, registration and deployment each require separate confirmation.

| Code | What it means and what to do |
|---|---|
| `host_capability_missing:engine_install_v1`, `server_capability_missing:engine_install_v1` | Upgrade the named role and restart it before requesting an installation preview. Existing engine commands remain available. |
| `invalid_engine_install` | Correct the input field or prerequisite named in the details, then preview again. |
| `git_version_unsupported` | A source build needs trusted Git 2.37 or newer for connection-address pinning. The confirmed job checks Git before any network contact; provide a suitable Git outside Keystone, then request a new preview. Operation details name the found and required versions. |
| `uninstall_interrupted` | Removal stopped after confirmation. Once the reported cause is corrected, run `keystone engine uninstall INSTALL_ID`, review the remaining entries, then run `keystone engine uninstall INSTALL_ID --confirm NEW_DIGEST`. Use the same host and installation ID. Do not remove the accounting records: the charge remains until the host verifies the directory is gone. |
| `installation_failed` | The installation failed, and free-form host errors remain private. Read `engine install status OPERATION` for bounded redacted diagnostics, fix the cause, then review a new preview rather than replaying the failed operation. |
| `strict_sandbox_unavailable`, `cgroup_kill_unavailable`, `strict_lock_missing`, `locked_archive_missing`, `locked_interpreter_missing`, `locked_tool_not_executable`, `unsafe_locked_path` | Strict installation prerequisites or verified locked inputs are unavailable. Provide the required confinement, delegated controls and complete verified lock before reviewing a new preview; strict mode never downgrades automatically. |
| `patch_inspection_limit` | Patch inspection exceeds its bounded read budget. Use a patch and target within the 8 MiB per-patch and 64 MiB per-job inspection budgets, then review a new preview. |
| `cancelled`, `timeout`, `oom`, `disk_limit`, `receipt_limit` | The installation stopped at cancellation or an execution limit. Inspect the same operation and private host diagnostics before deciding whether to review a new preview with suitable limits. |
| `insufficient_memory_headroom`, `insufficient_disk_headroom` | Exit 4. The message gives the bytes requested and the bytes available to this build after reserves and existing commitments. Free the named resource and confirm the same preview again, or preview a description with a lower limit. Keystone does not evict models to make room. |
| `memory_headroom_unknown`, `disk_accounting_unknown` | Keystone could not measure installation capacity. Check the host observations before trying again; an unknown amount is not free space. |
| `process_identity_unavailable`, `process_ownership_unknown`, `cgroup_ownership_unknown`, `uninstall_preflight_failed` | Keystone cannot prove process ownership or safe cleanup. Inspect the same operation on its host; do not delete its files or assume its capacity has been released. |
| `uninstall_inventory_limit` | Exit 2. The details name the measured value and limit (entries, depth, bytes or inventory time). Preview does not delete files. Correct the cause and run `keystone engine uninstall INSTALL_ID` to review what remains. |
| `uninstall_mount_boundary` | A different filesystem is mounted inside the installation. Unmount it, then run `keystone engine uninstall INSTALL_ID` again. Keystone does not descend into the mount. |
| `uninstall_root_changed` | Keystone cannot verify the directory whose removal began. If the directory was replaced, leave the replacement alone and restore the original before requesting a new preview. Some filesystems change device numbers after a reboot. In that case, verify that the original filesystem is mounted and identify the interrupted installation on the host. Remove only that installation directory by hand, leaving its parent and the host records intact. Reconciliation releases the charge once it verifies that the directory is gone. |
| `install_root_busy`, `operation_busy` | Another operation holds the installation lock. Inspect the active operation and wait for it to finish before trying again. |
| `interpreter_measurement_timeout`, `interpreter_unavailable`, `interpreter_version_mismatch`, `invalid_python_version`, `missing_prerequisite`, `prerequisite_version_mismatch`, `cuda_toolkit_prerequisite_mismatch`, `invalid_tool` | An exact interpreter or host tool prerequisite could not be verified. Check the private host diagnostics and provide the declared prerequisite outside Keystone before reviewing a new preview. |
| `download_client_failed`, `download_dns_failed`, `download_failed`, `download_origin_refused`, `download_redirect_refused`, `invalid_mirror_origin`, `invalid_remote_origin`, `remote_origin_unresolved`, `offline_artifact_unavailable`, `offline_copy_failed`, `offline_source_unavailable`, `unsafe_download_destination`, `unsafe_or_oversized_mirror_input` | A declared input could not be fetched safely. Inspect the private host diagnostics and declared origin or local input; correct the cause before reviewing a new preview. |
| `archive_checksum_mismatch`, `archive_depth_limit`, `archive_entry_limit`, `artifact_size_mismatch`, `artifact_wheel_identity_mismatch`, `binary_patch`, `duplicate_archive_path`, `invalid_patch`, `patch_context_mismatch`, `source_path_encoding`, `source_symlink_cycle`, `source_symlink_escape`, `source_tree_hash_mismatch`, `truncated_archive`, `unsafe_archive`, `unverified_patch` | An input failed content, identity, path or inspection checks. Check the declared source, archive or patch against the private host diagnostics; do not bypass the check, and review a new preview after correcting it. |
| `declared_build_package_missing`, `declared_build_package_version_mismatch`, `distribution_metadata_missing`, `duplicate_installed_distribution`, `empty_output_manifest`, `installed_engine_missing`, `installed_version_mismatch`, `invalid_installer_report`, `invalid_installer_report_name`, `unexpected_built_wheel` | The build or final installed-output inspection failed. Inspect the private host diagnostics and package metadata; correct the build inputs before reviewing a new preview. |
| `command_failed` | A child command exited unsuccessfully. `engine install status OPERATION` shows its phase, program name, exit code or signal, the host's `log_path`, and a bounded redacted `log_tail`. Correct the reported cause before reviewing a new preview. |
| `blocking_worker_failed`, `empty_argv`, `installation_incomplete`, `invalid_complete_receipt`, `invalid_job_record`, `invalid_receipt_ownership`, `plan_path_outside_receipt`, `stored_plan_mismatch` | The installation record or worker could not be used safely. Inspect the same operation and private host diagnostics; do not reconstruct completion evidence or replay the operation. |
| `completion_record_unavailable` | The installation has no valid completion evidence for registration. Inspect the same operation on its host. Do not recreate its records; if evidence is unavailable, review a separate installation preview. |
| `registration_verification_timeout` | Registration verification exceeded the total add deadline. Inspect the host’s engines list before trying registration again; do not rebuild the installation merely because verification timed out. |
| `registration_verification_cancelled` | Registration verification was cancelled. Inspect the host’s engines list before deciding whether to run the separate registration command again. |
| `operation_conflict` | The ID belongs to different inputs. Inspect that operation before making a separate request. |
| `operation_not_found`, `invalid_operation_id` | Check the selected host and use the exact operation ID from its preview. A preview cancelled before installation leaves nothing to uninstall. |
| `install_root_unavailable` | Supply a protected writable installation directory under the executing user's home. Do not use sudo or another identity. |
| `python_unavailable` | Make the exact declared interpreter available outside Keystone, then preview again. |
| `installation_busy` | Another operation holds the installation lock, or the host is busy with model initialization or recovery. Wait for the current operation to finish and retry. This refusal does not mean a deployment is using the installation. |
| `input_staging_full`, `input_staging_busy` | Inspect existing operations and wait for active transfers or unused-input expiry before uploading again. |
| `input_limit`, `invalid_list_limit` | Use the size, file count or page-size bounds named in the details. |
| `upload_digest_mismatch`, `upload_offset_mismatch` | Check the unchanged input file and upload it from the beginning before previewing again. |
| `result_limit` | Inspect the operation and its completion record on the host; its result cannot be transferred within the limit. |
| `result_digest_mismatch`, `invalid_result_offset` | Read the same operation again from the beginning. Do not start another build. |
| `engine_install_accounting` | Exit 13. Keystone could not safely read or record installation accounting. This is not a shortage of memory or disk. Inspect the same operation; an uncertain result does not release a charge. |
| `confirmation_required` | Supply the complete digest from the preview and the requested name. `--yes` never replaces the digest. Missing, truncated or malformed digests do not authorize installation or removal. |
| `confirmation_stale` | Exit 2. The digest no longer identifies the retained plan, or its inputs or host facts changed. Changed description, patch or lock bytes are refused before capacity is checked; no build is started or charged. To see an earlier result, use `engine install status OPERATION`. To install changed inputs, review a fresh preview and confirm its new digest. |
| `installation_in_use` | Stop deployments using the installation and remove its engine registration before uninstalling. Retained deployment bindings must no longer use it. |
| `usage_unavailable` | Keystone cannot prove that removal is safe. Restore the host connection and inspect its usage before trying again. |
| `invalid_install_receipt` | The completed installation's receipt is missing or invalid, the managed output does not match retained role evidence, or registration is using the wrong identity or role records. Check the installation role’s user, home/data environment, configuration and state directory. Status retains the charge if it cannot verify completion. Do not recreate a missing receipt or completion record; if you need a replacement installation, preview it separately. |
| `outcome_unknown`, `agent_unreachable` | The change may have happened. Restore the connection and inspect the same operation. For an interrupted uninstall, preview the same installation and confirm the new digest; do not start a new build. If an older host recorded only its confirmation and the job record is missing, Keystone cannot verify the remaining directory and retains the charge. |

A build tool can print a success message before it exits. If the host loses
the command's exit status, the installer reports `outcome_unknown`. It keeps
the build's resources set aside until it can verify what happened. Check
`engine install status OPERATION` instead of starting another installation.

See [Prepare an engine](engines.md#prepare-an-engine) for the confirmation,
resource-limit and download warnings.
