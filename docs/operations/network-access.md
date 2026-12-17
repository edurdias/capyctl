# Reaching inference from other machines

Keystone's inference endpoint is the OpenAI-compatible API that clients send
requests to. From 0.1.0 it listens on every interface of the machine and
requires an API key, so a laptop, a phone or a Tailscale peer can use the models
on your GPU machine without extra software. This page explains where the key is,
how to narrow who can connect, and how to put the endpoint on the internet
safely.

Everything here applies to `keystone start standalone` and `keystone start server`. A
host role has no inference listener of its own; the server forwards to it over
its private ingress.

## Default

| | |
|---|---|
| Address | `0.0.0.0:8443` (all interfaces, port 8443) |
| Protocol | plain HTTP |
| Authentication | `Authorization: Bearer <api key>` required on every request |
| Initial key | `default`, generated with 256 random bits |

The initial key lives in an owner-only file under the role's state directory.

Standalone (the state root is `~/.local/state/keystone` unless `--state-dir` or
`KEYSTONE_STATE_DIR` names another; the packaged system unit uses
`/var/lib/keystone/standalone`):

```bash
grep '^api_key:' ~/.local/state/keystone/identity/credentials
```

Server (created by `keystone init server` in the document's `identity_dir`):

```bash
sudo -u keystone python3 -c 'import json; print(json.load(open("/var/lib/keystone/server/identity/server-credentials.json"))["api_key"])'
```

I create keys over loopback or an encrypted connection: the creation response contains the secret. I transfer the key to its client over an encrypted path. On the client I read it without echoing it or putting it in shell history:

```bash
read -rs KEY
printf 'Authorization: Bearer %s\n' "$KEY" | curl -H @- http://<host>:8443/v1/models
unset KEY
```

`<host>` is the GPU machine's LAN name or address, or its Tailscale name. A
request without the key, or with a wrong one, is answered `401`.

The address follows the usual settings rule (see the
[settings reference](configuration.md#listeners)): `--listen` for one run, then
`KEYSTONE_INFERENCE_ADDR`, then `listeners.inference.bind` in the document
(`server.listeners.inference.bind` in a standalone document), then
`0.0.0.0:8443`. IPv6 is accepted (`[::]:8443`).

## Named keys

On the server or standalone machine, I give each client a separate key. A role
holds at most 16 active keys, the original one included:

```bash
keystone inference keys create notebook
```

```text
Inference key created

  Name               notebook
  ID                 ik_01M9EAVRY4VT4YJFE8F9H4BXPW
  Created            2026-12-09 21:20:29 UTC
  Key (shown once)   <key>
```

`create` shows the secret once on a terminal. To script it, pass `--key-file PATH` and `--json`: the file must be new, in a directory I own with mode 0700, with no symlinks. The file is mode 0600; only metadata goes to stdout. Without `--key-file`, a pipe or redirection is refused before the key is created. The **Inference keys** page in the signed-in UI offers the same actions.

The original key stays in the list as `default`:

```bash
keystone inference keys list
```

```text
NAME       ID                              CREATED
default    ik_01M9EAMBPHRPJTBKQFB3GMQ8D9   2026-12-09 21:16:26 UTC
notebook   ik_01M9EAVRY4VT4YJFE8F9H4BXPW   2026-12-09 21:20:29 UTC
```

A client sends a named key the same way as the original one. This role had no
deployment, so its model list is empty; the last line is the HTTP status:

```bash
read -rs KEY
printf 'Authorization: Bearer %s\n' "$KEY" | curl -s -w '\n%{http_code}\n' -H @- http://127.0.0.1:8443/v1/models
```

```text
{"data":[],"object":"list"}
200
```

To remove a client's access I revoke its key by name or ID:

```bash
keystone inference keys revoke notebook
```

```text
Inference key revoked

  Name      notebook
  ID        ik_01M9EAVRY4VT4YJFE8F9H4BXPW
  Created   2026-12-09 21:20:29 UTC
```

The same request with the revoked key is then refused:

```text
{"code":"unauthorized","message":"missing or invalid api key"}
401
```

The scripted form of `create` writes the secret to a new private file and prints
only metadata:

```bash
install -d -m 0700 "$HOME/.keystone-keys"
keystone inference keys create laptop --key-file "$HOME/.keystone-keys/laptop.key" --json
```

```text
{"api_version":"1","key":{"created_at_ms":1796851254157,"id":"ik_01M9EAWGWDZ2VNGV3YV9B4K83Q","name":"laptop"}}
```

A name starts with a lowercase letter or digit and uses 1–32 lowercase letters, digits, hyphens, underscores or dots. The `ik_` prefix is reserved. Do not use secrets or personal data in names. Revoking a key frees its name and one of 16 slots; scripts should revoke by stable ID instead. There is no rename or rotate command. To replace a key, create another, update the client, then revoke the old one. At least one active key must remain. The name `default` can be used again.

A stolen key can call every model and use its capacity until revoked. Revocation stops new requests immediately; accepted requests, including streams, finish. Use Stop to end accepted work. Keys cannot manage the role. Plain HTTP does not protect keys, prompts or answers: use an encrypted private network or a TLS proxy beyond one machine.

Before upgrading from 0.2.x, back up the role state. The old shared key becomes `default`, and its file is not rewritten, even after revocation. A backup predating revocation restores the old key: revoke it again before reopening network access. Downgrading requires restoring the pre-upgrade store, not just replacing the binary. Rotating the administrator token does not rotate inference keys.

Only the server checks inference keys, so an older host needs no new protocol capability. An older CLI does not recognize the command; a newer CLI reports `unsupported` against an older server. Stop there: never copy `default` or substitute an administrator token.

## Narrow to a Tailscale address

Tailscale encrypts traffic between your devices, so plain HTTP is acceptable
there. Binding to the machine's tailnet address keeps the endpoint off the LAN
and every other interface:

```bash
keystone start standalone --listen "$(tailscale ip -4):8443"
```

To keep it, state the same address in the document instead:

```yaml
# standalone.yaml (a server document has the same block at the top level)
server:
  listeners:
    inference:
      bind: "100.64.0.21:8443"   # this machine's `tailscale ip -4`
      authentication: api_key
```

In the tailnet policy file, allow only your own devices to reach port 8443 on
the GPU machine, for example:

```json
{
  "tagOwners": {"tag:gpu": ["autogroup:admin"]},
  "acls": [
    {"action": "accept", "src": ["autogroup:member"], "dst": ["tag:gpu:8443"]}
  ]
}
```

Tag the GPU machine `tag:gpu`. Keep the API key on: the tailnet decides who can
connect, the key decides who can use the models.

## Loopback only

To serve only programs on the GPU machine itself, as releases before 0.1.0 did:

```bash
keystone start standalone --listen 127.0.0.1:8443
```

or set `listeners.inference.bind: "127.0.0.1:8443"` in the document. The
`KEYSTONE_INFERENCE_ADDR` variable does the same for a service unit
(`/etc/keystone/standalone.env` or `server.env`).

## Turning the key off

There are three ways, highest precedence first:

- `--no-inference-auth` for one run;
- `KEYSTONE_INFERENCE_AUTH=none` in the environment (`api_key` turns it back on);
- `listeners.inference.authentication: none` in the document
  (`server.listeners.inference.authentication` in standalone).

When the key is off and the address is not loopback, the role prints this at
start, before it accepts connections:

```
WARNING: the inference endpoint on 0.0.0.0:8443 accepts requests without an API key.
Inference keys are inactive. Anyone who can reach this address can use your models and GPU.
Set listeners.inference.authentication: api_key, or bind to 127.0.0.1 or a Tailscale address with --listen.
```

and `keystone status` shows `inference: unauthenticated on 0.0.0.0:8443`. On a
loopback address nothing is printed.

Do not turn the key off beyond loopback. Anyone who can reach the address can
then run any model you have deployed, wake parked models, and use your GPU and
power, and on a shared or public network that is everyone nearby. There is no
fallback key: if the credentials file cannot be read, the role refuses to start.

## Trace headers

With [tracing](configuration.md#tracing) on, the router reads a caller's
`traceparent` and `tracestate` only after the API key is accepted. A request
that fails authentication gets no span, and its trace headers are not read,
so a client without the key cannot make Keystone record or export anything.
With the key off, no caller is authenticated. Anyone who can reach
the address can choose whether its requests are sampled, and so add spans to
your collector's load, up to Keystone's bounded queue. Trace headers never
reach an engine from the network: Keystone replaces them with its own, and
sends them only to a launch with engine tracing.

## Internet exposure through a TLS reverse proxy

Keystone does not terminate TLS. To reach the endpoint from the internet, keep Keystone
on `127.0.0.1:8443` (or on the tailnet address, with the proxy on another
tailnet machine) and put a TLS reverse proxy in front of it. With Caddy, which
obtains and renews the certificate itself:

```
models.example.com {
    reverse_proxy 127.0.0.1:8443 {
        flush_interval -1
    }
}
```

`flush_interval -1` keeps streaming responses streaming instead of buffering
them. Keep the API key on: the proxy provides encryption, not authentication.
Open only port 443 to the internet, never 8443.

## Web UI off the machine

The [web UI](../guide/web-ui.md) and the management API share the management
listener, which stays on loopback (`127.0.0.1:7443`) unless the role allows it
off the machine. One setting does that, in any of these forms:

- `remote: true` on the management listener in the document
  (`listeners.management.remote` on a server,
  `server.listeners.management.remote` in a standalone document);
- `--management-remote` on `keystone start standalone` or `keystone start server`;
- `KEYSTONE_MANAGEMENT_REMOTE=true` in the environment (`false` turns it off
  for that run).

Without it, a non-loopback management address is refused at start, as before.
With it, the management address may be any address with a port. Bind the
machine's Tailscale address to keep the UI on your tailnet:

```yaml
# standalone.yaml (a server document has the same block at the top level)
server:
  listeners:
    management:
      bind: "100.64.0.21:7443"   # this machine's `tailscale ip -4`
      remote: true
```

The UI is plain HTTP and Keystone prints no warning about it: the network
provides the protection. In the tailnet policy file, allow only your own
devices to reach port 7443, as for [inference](#narrow-to-a-tailscale-address).

From another machine, only a signed-in browser is accepted. The admin token
is accepted only from the machine itself (loopback, or the machine's own
address), and never on a request that carries `X-Forwarded-For` or
`Forwarded`, so a proxy cannot pass it through. CLI commands on the machine
keep working with any bind; on `0.0.0.0` or `::` they connect through
loopback.

### Sign-in links and `public_address`

`keystone open ui` prints a sign-in link for the address a browser should use:
`--address <origin>` if given, else `public_address`, else the bind address
when it is a specific one. Set `public_address` to an origin (scheme, host
and port, no path) when the browser reaches the UI at another name than the
bind address, for example a LAN name:

```yaml
server:
  listeners:
    management:
      bind: "0.0.0.0:7443"
      remote: true
      public_address: "http://gpu-box:7443"
```

The browser's requests that change something must come from the address they
are sent to, or from `public_address`; others are refused `403
origin_refused`.

### HTTPS with `tailscale serve`

`tailscale serve` gives the UI an HTTPS name on your tailnet with a
certificate, while Keystone stays on loopback. No `remote` is needed; name the
HTTPS origin in `public_address`:

```yaml
server:
  listeners:
    management:
      bind: "127.0.0.1:7443"
      public_address: "https://gpu-box.tail1234.ts.net"
```

```bash
tailscale serve --bg 7443
```

Sign-in links then use the HTTPS name. Requests through `tailscale serve`
carry `X-Forwarded-For`, so they are accepted only with a browser session,
never with the admin token.

### When Tailscale starts after Keystone

A role whose management `bind` names the Tailscale address fails to start
when that address does not exist yet, as at boot when `tailscaled` comes up
after Keystone; the listener cannot bind, like any listener. Either bind
`0.0.0.0:7443` (with `remote: true`) and limit who can reach the port with the
tailnet policy or a firewall, or order the role's service after Tailscale with
a drop-in (`systemctl edit keystone-standalone`):

```ini
[Unit]
Wants=tailscaled.service
After=tailscaled.service
```

### Risks you accept with `remote`

- **Plain HTTP off the machine.** On a plain LAN, the session cookie travels
  unencrypted, and so do host invitation secrets, prompts and replies in the
  playground, engine logs and configuration. Use Tailscale, or
  `tailscale serve` for HTTPS.
- **Custom engines from any session.** Anyone holding a signed-in browser who
  can reach the address can add a custom engine, which runs any program as the
  Keystone user. The tailnet policy or your LAN is the only boundary. On a
  server, that reaches every enrolled host.
- **A session is as strong as the admin token.** Revoking it does not undo
  what it ran.
- **The cookie is sent to every port on the same host name.** Browsers do not
  separate cookies by port, so another web server on the same name and a
  different port receives it.

## Outbound model-hub access

Listener settings control inbound traffic, not whether an engine can contact
the model hub. Keystone starts every engine with its model-hub offline switches
pinned (`HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` for vLLM, SGLang,
Python TensorFold and custom engines; `HF_HUB_OFFLINE=1` for native TensorFold;
`--offline` for llama.cpp). Neither setting blocks arbitrary network traffic or
changes how Keystone downloads a declared remote source. See the
[per-engine offline rules](configuration.md#offline-model-loading).

## What is never exposed

- **Management with the admin token.** The management API (deploy, start,
  stop, status) accepts its admin token only from the machine itself, on every
  role and in every release; the listener stays on loopback unless you
  [allow the web UI off the machine](#web-ui-off-the-machine), and then only a
  signed-in browser is accepted from elsewhere. A server's
  bootstrap and control listeners keep mutual TLS for enrolled hosts.
- **Engines.** Every engine listens on loopback ports only. vLLM and SGLang
  each get a key generated for that launch and checked by Keystone's guard;
  TensorFold has no key. The router
  is the only path from the network to an engine, and it forwards only the
  allowlisted inference routes: `POST /v1/chat/completions`,
  `POST /v1/systemone` for decision and extraction models and
  `POST /v1/embeddings` for embedding models. A host's ingress checks each
  request against the same closed contract the router uses, choosing
  `questions` or `fields` for `/v1/systemone` from the launch's `api`, never
  from the body. The host buffers whole requests under the router's
  effective `max_buffered_bytes_total` bound (default 64 MiB, hard ceiling 512 MiB):
  the smallest value across hosts' current durable
  `resource_policy.queue.max_buffered_bytes_total` policies
  (`host.resource_policy.queue.max_buffered_bytes_total` in standalone).
  At most 64 requests across all inference kinds share that original-body byte
  budget, reserved before reading and held through forwarding. Authenticated
  wire rewriting may add at most 4 KiB per request, so raw-body exposure is
  at most B + 256 KiB (hard ceiling 512 MiB + 256 KiB), not 64 times B.
  Parsing and serialization add O(B) working memory, so this is not a total-RSS
  limit. Existing buffered bodies remain charged on a
  configuration shrink; new reads must fit the new budget as they drain.
  When both peers advertise `inference_body_limits`, ephemeral updates and
  application acknowledgements travel over their existing authenticated
  bidirectional mTLS host session, including configuration refreshes. The
  router uses the confirmed bound conservatively during transitions.
  A new server with an older host refuses above the host's 8 MiB limit
  upfront, never forwarding; a new host with an older server retains 8 MiB.
  Transport refusals return HTTP 413 `request_too_large` naming the actual
  limit, not `engine_rejected`; genuine engine 413 responses remain
  `engine_rejected`. Content retention does not change.
  The extraction contract still accepts at most four images or one PDF asset,
  never both, checks setting shapes, and refuses unknown settings;
  engine-specific decoded-media and page limits still apply
  ([Extraction requests](../guide/requests.md#extraction-requests)).
  An embedding answer passes on as it arrives without being held whole;
  decision and extraction responses are read whole up to 16 MiB, and a
  longer response is uncertain, never replayed and held until verified stop.
  A model running across machines also opens peer ports; see below.

## Multi-node groups

A model running across machines ([One model across machines](../guide/several-machines.md#one-model-across-machines))
keeps its API and control endpoints on loopback, behind the same keys. Its
members also talk to each other on ports that have no authentication:

- the rendezvous port on the head, from `--rendezvous-ports` (default
  `25000-25099`), on every interface;
- the engine's own ports, which Keystone does not choose: the gloo ports of the
  CPU process group on each member, vLLM's broadcast queue port, an extra port
  TensorFold opens on rank 0, for SGLang with DP attention `P+1` to `P+6` and
  `P+13` from the rendezvous port `P` plus one kernel-picked port per DP rank,
  and NCCL's dynamic ports.

The engines exchange pickled Python objects over these ports. Anyone who can
reach them can likely run code as the user the engine runs as, and read the
per-launch keys inside that process; at the least they can disturb or crash
the group. This holds on every network the machines are on, including a
wireless or overlay network such as a tailnet.

Keystone checks no firewall. Keep group machines on a private direct link, and
block the ports above on every other interface. Status marks every group
`peer transport unauthenticated` (`"peer_transport": "unauthenticated"` in
JSON). Each listener, the address it binds and example firewall rules:
[Ports a group opens](../guide/several-machines.md#ports-a-group-opens).

## Upgrading from an earlier release

Keystone never rewrites your configuration. A document an earlier release
generated keeps its `127.0.0.1:8443` inference bind, so inference stays on the
machine until you change it. To serve the network, set the bind to
`0.0.0.0:8443` (or the machine's Tailscale address) or start with
`--listen 0.0.0.0:8443`. Newly generated documents already use `0.0.0.0:8443`.
