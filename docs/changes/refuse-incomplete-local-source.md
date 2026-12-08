# Status: Refuse an incomplete local source for vLLM and SGLang — 2026-12-07 (branch `fix/refuse-incomplete-local-source`)

For issue #371 and SPEC §13.3 (T67). vLLM and SGLang start with the Hub offline switches pinned, so a local model directory without a config or tokenizer file cannot fetch what it lacks. The owning host now refuses such a launch by name before it is accepted, journaled or started.

The check (`capyctl_config::local_source`) runs only when the model path is an existing directory. It requires a config file (`config.json` or `params.json`) and one tokenizer vocabulary file (`tokenizer.json`, `tokenizer.model`, `tokenizer.model.v3`, `tekken.json`, `spiece.model`, `sentencepiece.bpe.model`, `vocab.json`, `vocab.txt`, `tiktoken.model` or `qwen.tiktoken`); `tokenizer_config.json` alone does not count. A draft model needs a config file and no tokenizer. vLLM's `--tokenizer` and `--hf-config-path` arguments lift the corresponding requirement; an argument that names an absolute path on the host is checked in its place and refused with the same code when the path is missing or is a directory without the file. The closed codes are `source_incomplete:config`, `source_incomplete:tokenizer` and `source_incomplete:draft_config`; none carries a path or a value.

Where it runs:

- A host agent's admission (`admit_launch_full`), right after the checkpoint is verified. Provisioning, a single launch and each group member's Launch all pass through it before the journal accepts anything, so the refusal is terminal: no key is stored, no ingress entry is registered and no claim is taken.
- The standalone role's embedded host, in the checkpoint gate before Initialize, with the same codes.

An earlier attempt checked inside the engine adapters, after the host had journaled the launch; a group Launch then waited out its deadline with `host effect remains unresolved`. That placement is not used.

Version skew (ADR 0017): a server's set of refusal codes is closed, and an unknown code ends the host's session. The server now advertises `source_incomplete` in `SessionReady`; a host sends the new codes only to a server that does. Toward an older server the host still refuses at once, with the baseline `unauthorized`, and names the missing part in its role log; that server treats `unauthorized` as a refusal a retry may clear, so the start uses its retry budget before failing. An older host under a new server does not check, and the engine fails as it starts, as before.

After such a refusal the operator adds the file and deploys again: the checkpoint digest covers every file in the directory, so the changed directory is a new measurement.

Tests: the check's unit tests; an agent test that a launch missing a tokenizer is refused with the code at provisioning and at delivery and leaves no key, ingress entry, claim or journal record; a two-host session test that a vLLM and an SGLang group launch with the tokenizer missing are answered at once on every member; an embedded-gate test; the protocol's version-skew test; the diagnostics and CLI message tests. Fixtures whose local model directory held only `config.json` gained a tokenizer file.

CPU and Fake-engine tests are not qualification. No live run was made: a native vLLM and a native SGLang launch from an incomplete source, and from a complete one with outbound networking denied, remain to be checked on a GPU host.

# Release note: Fixes

- **A vLLM or SGLang model whose files are incomplete is refused before it starts.** If the model's directory on the host has no config file or no tokenizer file (often a `model.source.huggingface.files` list that leaves one out), the start is refused at once with `source_incomplete:config` or `source_incomplete:tokenizer` (`source_incomplete:draft_config` for a draft model), and `capyctl start` and `capyctl status deployment` say what to add. Before, the engine started offline and failed later. Add the file, deploy the model again and start it. See [what the source must hold](../operations/configuration.md#what-a-vllm-or-sglang-source-must-hold).
