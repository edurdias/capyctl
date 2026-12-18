# keystone documentation

This directory holds the user documentation for keystone 0.1.8 and the design and
process records its contributors work from. The project overview and
quickstart are in the repository [`README.md`](../README.md).

## Using keystone

| Document | Contents |
|---|---|
| [`guide/index.md`](guide/index.md) | The user guide, also published on the website: install, one machine and several, adding engines (custom engines included), deploying, requests (request IDs and metrics included), parking and switching. |
| [`operations/install.md`](operations/install.md) | Release assets and `install.sh`, systemd units per role, file locations, restart versus drain, exit codes, discrete NVIDIA GPUs, running in a container, upgrade (including to 0.1.0) and rollback. |
| [`operations/migration-0.5.0.md`](operations/migration-0.5.0.md) | Step-by-step migration guide for operators upgrading from `0.4.0` to `0.5.0` (standalone, multi-machine, and container deployments). |
| [`operations/configuration.md`](operations/configuration.md) | Every setting with its YAML field, flag and environment variable, `--set` and `keystone config show`. |
| [`operations/network-access.md`](operations/network-access.md) | Reaching the inference endpoint from other machines: the API key, narrowing to loopback or a Tailscale address, turning the key off, a TLS reverse proxy. |
| [`operations/data-retention.md`](operations/data-retention.md) | What Keystone keeps about requests, where and for how long, and how to keep engine logs in memory only. |
| [`guide/controller.md`](guide/controller.md) | Driving Keystone from a program through the management API: the admin token, the snapshot, creating, replacing and starting deployments, idempotency keys, revisions, events, request IDs and which errors to retry. |
| [`operations/release-notes-0.1.0.md`](operations/release-notes-0.1.0.md) | Release notes for 0.1.0. |
| [`operations/release-notes-0.1.1.md`](operations/release-notes-0.1.1.md) | Release notes for 0.1.1. |
| [`operations/release-notes-0.1.2.md`](operations/release-notes-0.1.2.md) | Release notes for 0.1.2. |
| [`operations/release-notes-0.1.3.md`](operations/release-notes-0.1.3.md) | Release notes for 0.1.3. |
| [`operations/release-notes-0.1.4.md`](operations/release-notes-0.1.4.md) | Release notes for 0.1.4. |
| [`operations/release-notes-0.1.5.md`](operations/release-notes-0.1.5.md) | Release notes for 0.1.5. |
| [`operations/release-notes-0.1.6.md`](operations/release-notes-0.1.6.md) | Release notes for 0.1.6. |
| [`operations/release-notes-0.1.7.md`](operations/release-notes-0.1.7.md) | Release notes for 0.1.7. |
| [`operations/release-notes-0.1.8.md`](operations/release-notes-0.1.8.md) | Release notes for 0.1.8. |
| [`examples/server.yaml`](examples/server.yaml) | Server role document: loopback management, inference on all interfaces behind the API key, networked enrollment and control listeners. |
| [`examples/host.yaml`](examples/host.yaml) | Host role document: private ingress, unified-memory resource policy, placement labels, and vLLM and SGLang installations. |
| [`examples/host-discrete.yaml`](examples/host-discrete.yaml) | Host role document for a discrete-GPU host (one 24 GB NVIDIA card): a `system` host-RAM domain and a `gpu0` device domain. |
| [`examples/standalone.yaml`](examples/standalone.yaml) | Standalone role document (embedded server and host on one machine), in the shape `keystone start standalone` generates. |
| [`examples/deployment-minimal.yaml`](examples/deployment-minimal.yaml) | The smallest deployment: `name`, `engine` and `model`, everything else defaulted. |
| [`examples/deployment-single.yaml`](examples/deployment-single.yaml) | vLLM deployment on one host, with `engine_config` and `timeouts`. |
| [`examples/deployment-spread.yaml`](examples/deployment-spread.yaml) | SGLang deployment of two instances spread over two hosts (`instances`, `placement`). |
| [`examples/deployment-multinode.yaml`](examples/deployment-multinode.yaml) | One vLLM model across two hosts: a tensor-parallel group of two ranks (`topology`, `placement.hosts`, head first). |
| [`examples/host-b.yaml`](examples/host-b.yaml) | The group's second host: the same engines as `examples/host.yaml` and its own `resource_policy.groups.peer_address`. |

Every example passes `keystone validate config`, the deployments also resolve
against `examples/host.yaml`, and the minimal one against
`examples/host-discrete.yaml`; `crates/keystone-cli/tests/validate_config.rs` checks
this. Host names, addresses, paths, fingerprints, byte budgets and durations
are placeholders. The examples show the schema; they are not tested engine
recipes, and passing validation does not mean an engine will start with them.

## Contributing to keystone

Start with [`AGENTS.md`](../AGENTS.md), the working agreement for human and
coding-agent contributors. It defines which documents are authoritative and
in what order.

| Document | Contents |
|---|---|
| [`SPEC.md`](SPEC.md) | The authoritative product requirements: architecture, interfaces, resource rules, configuration, delivery gates and the T01–T40 acceptance matrix. Where any other document disagrees, the spec wins. |
| [`design/0000-full-picture.md`](design/0000-full-picture.md) | The overall design and how the parts fit together, recorded around the spec. |
| [`design/adr/`](design/adr/) | Architecture decision records (ADR 0001 onwards). An ADR that amends the spec says so. |
| [`design/milestones/`](design/milestones/) | Milestone designs and plans (F0 foundation, F1 vLLM path, F2 SGLang and the two-host program). |
| [`runbooks/f2-current-status.md`](runbooks/f2-current-status.md) | The single status record: what is done, what remains and what is queued next. |
| [`changes/`](changes/) | One file per change merged since the last release: its status entry and its release note, folded into the status record and the release notes when a release is cut. |
| [`runbooks/`](runbooks/) | Operational records kept by the maintainers: live-run evidence, engine environment notes and the carried [vLLM development-mode warning](runbooks/vllm-development-mode-warning.md). |
| [`plans/`](plans/) | Implementation plans, one per slice of work. |
| [`specs/`](specs/) | Design notes for individual features written ahead of their plans. |

The milestone, runbook and plan documents are working records. Most describe
the state of the work when they were written; the spec and the status runbook
are the current references.
