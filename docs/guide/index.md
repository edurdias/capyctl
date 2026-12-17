# Keystone documentation

Keystone runs vLLM, SGLang, TensorFold and llama.cpp models on GPU machines you own,
and any other inference server as a [custom engine](engines.md#custom-engines). It
parks the models nobody is using, which frees their GPU memory, and wakes the
one a request asks for. Clients use one OpenAI-compatible endpoint, on your
network, with an API key.

Start here:

1. [How it works](how-it-works.md): one picture of the parts, and what parks
   and wakes mean.
2. [Install](install.md) Keystone with one command.
3. [Run on one machine](one-machine.md): add an engine, start, deploy, send a
   request.
4. [Run on several machines](several-machines.md): one server, several GPU
   machines.

Tasks:

- [Install an engine](install-engines.md): vLLM, SGLang or TensorFold in a
  virtual environment, or a llama.cpp build, step by step.
- [Add an engine](engines.md): register the vLLM, SGLang, TensorFold or llama.cpp you have,
  or another program as a [custom engine](engines.md#custom-engines).
- [Deploy a model](deploy.md): the deployment file; start, stop, delete.
- [Make a request](requests.md): curl, streaming, the Python client, other
  machines, decision requests, and
  [request IDs and metrics](requests.md#request-ids-and-metrics).
- [Give each client its own key](../operations/network-access.md#named-keys):
  create, list and revoke named inference keys; a role holds 16 at most.
- [Configure a coding agent](harnesses.md): set up Pi, omp or OpenCode with its own inference key, then refresh or remove its provider.
- [Parking and switching](parking.md): more models than your GPU holds.
- [How requests wait and models switch](parking.md#how-requests-wait-and-models-switch):
  two apps, two models, one GPU.
- [The web UI](web-ui.md): watch and run your setup from a browser on your
  desktop or phone; sign in with `keystone open ui`.
- [Driving Keystone from a controller](controller.md): the management API
  from a program: create, start, watch, retry.
- [Desktop integrations](desktop.md): a scoped, revocable grant that gives a
  panel or local automation status and limited controls without the
  administrator's credential.
- [Run in a container](../operations/install.md#running-in-a-container): a
  host or standalone role as the main process of a container.

Reference: [CLI](/docs/reference/cli/), [configuration files](configuration.md),
[settings](../operations/configuration.md), [engine options](engine-flags.md),
[network access](../operations/network-access.md),
[data retention](../operations/data-retention.md),
[installer options](installer.md), [exit codes and errors](errors.md).

What changed in the latest release: [release notes for 0.4.0](../operations/release-notes-0.4.0.md).

Keystone 0.3.0 can [prepare an engine after explicit confirmation](engines.md#prepare-an-engine).
Manual vLLM, SGLang or TensorFold installations, llama.cpp builds and other servers
still work; [Install an engine](install-engines.md) shows how. Keystone never
changes GPU drivers, CUDA or system packages. Models come from a directory on
your machine or from Hugging Face.
