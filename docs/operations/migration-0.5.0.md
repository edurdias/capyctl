# Migrating from CapyCTL (`<= 0.4.0`) to Shardio Keystone (`0.5.0`)

As of `0.5.0`, **CapyCTL** is renamed to **Shardio Keystone** (`keystone`) under the
`shardiolabs` GitHub organization ([ADR 0054](../design/adr/0054-rename-keystone.md)).

There are **no compatibility aliases** for `capyctl`: `0.5.0` starts with a fresh state
directory, fresh credentials, and fresh host enrollment. The inference runtime, scheduler,
and store schema (stamp 72) are unchanged from `0.4.0`.

---

## What stays untouched vs. what starts fresh

| Keep as-is (no re-download or rebuild) | Starts fresh in `0.5.0` |
|---|---|
| Model weights (`model_store.path`, Hugging Face cache) | Persisted state (`~/.local/state/keystone`, `/var/lib/keystone`) |
| Existing engine environments (`vllm`, `sglang`, `tensorfold`, `llama-server`) | Engine registrations (`engines.yaml`, `custom-engines.yaml`) — re-run `keystone engine add` against your existing paths |
| Deployment YAML specs (reuse with `keystone deploy`) | API keys, admin tokens, and browser UI sessions |
| Custom engine manifests (`kind: custom_engine`) | Multi-machine mTLS certificates and host enrollments |
| GPU drivers, CUDA, Docker/container runtimes | Systemd unit files (`keystone-*.service`) and `KEYSTONE_*` env vars |

> **Important:** Do **not** point `keystone 0.5.0` at an existing `capyctl 0.4.0` state
> directory. Keystone checks for `.keystone-managed-runtime` and will refuse to start
> (exit code `2`) if it sees a CapyCTL runtime directory. Leaving the old `capyctl` state
> directory untouched also gives you a clean rollback path if you need to revert to `0.4.0`.

---

## Complete rename reference

| Surface | CapyCTL (`<= 0.4.0`) | Shardio Keystone (`>= 0.5.0`) |
|---|---|---|
| Binary | `capyctl` | `keystone` |
| Installer | `https://edurdias.github.io/capyctl/install.sh` *(pinned to `0.4.0`)* | `https://labs.shardio.ai/keystone/install.sh` |
| Repository | `edurdias/capyctl` | `shardiolabs/keystone` |
| Recipes | `edurdias/capyctl-recipes` | `shardiolabs/recipes` |
| Release archives | `capyctl-<ver>-linux-<arch>.tar.gz` | `keystone-<ver>-linux-<arch>.tar.gz` |
| User config / state / data | `~/.config/capyctl`, `~/.local/state/capyctl`, `~/.local/share/capyctl` | `~/.config/keystone`, `~/.local/state/keystone`, `~/.local/share/keystone` |
| System config / state / user | `/etc/capyctl`, `/var/lib/capyctl`, user/group `capyctl` | `/etc/keystone`, `/var/lib/keystone`, user/group `keystone` |
| Systemd units | `capyctl-{standalone,server,host}.service` | `keystone-{standalone,server,host}.service` |
| Environment variables | `CAPYCTL_*` (`CAPYCTL_STATE_DIR`, `CAPYCTL_CONFIG`, `CAPYCTL_SET__*`, `CAPYCTL_APPROVE_ENV`, `CAPYCTL_ENGINE_ADD_ENV`, `CAPYCTL_{VLLM,SGLANG,TENSORFOLD,LLAMACPP}_BIN`, `CAPYCTL_INSTALL_*`) | `KEYSTONE_*` (same suffixes) |
| JSON metadata key (`/v1/models`, metrics, video jobs) | `"capyctl"` | `"keystone"` |
| Video callback headers | `X-Capyctl-Timestamp`, `X-Capyctl-Signature` | `X-Keystone-Timestamp`, `X-Keystone-Signature` |
| Coding-agent provider key (`pi`, `omp`, `opencode`) | `capyctl` | `keystone` |

---

## 1. Standalone migration (single machine)

### Step 1 — Record your current engines and deployments

Before stopping CapyCTL, capture your registered engine paths and active deployments so
you can recreate them in a minute:

```bash
capyctl engine list --format json > ~/capyctl-engines-backup.json
capyctl list deployments --format json > ~/capyctl-deployments-backup.json
capyctl config show --format json > ~/capyctl-config-backup.json
```

### Step 2 — Drain and stop CapyCTL

Remember that `systemctl stop` leaves engines running (`KillMode=process`). Drain first
so every GPU process exits cleanly before you start Keystone:

```bash
# User install / foreground standalone:
capyctl drain standalone

# If running as a systemd user service:
systemctl --user stop capyctl-standalone
systemctl --user disable capyctl-standalone

# Or if running as a system service:
sudo -u capyctl env CAPYCTL_STATE_DIR=/var/lib/capyctl/standalone \
  capyctl drain standalone
sudo systemctl stop capyctl-standalone
sudo systemctl disable capyctl-standalone
```

Confirm no inference engine processes remain on your GPUs (`nvidia-smi`).

### Step 3 — Install Shardio Keystone `0.5.0`

```bash
curl -fsSL https://labs.shardio.ai/keystone/install.sh | sh
keystone --version
# keystone 0.5.0
```

For system-wide installation under `/usr/local/bin` and systemd units, see
[Installing and operating Keystone as a service](install.md).

### Step 4 — Port your configuration (if you use a custom YAML file)

If you ran `capyctl start standalone` with defaults (no custom config), skip to Step 5.

If you maintain a standalone config file (for example `~/.config/capyctl/standalone.yaml`
or `/etc/capyctl/standalone.yaml`):

1. Copy it to `~/.config/keystone/standalone.yaml` (or `/etc/keystone/standalone.yaml`).
2. Update `state_dir`, `server.state_dir`, and `host.state_dir` to point at a **new**
   Keystone path (for example `~/.local/state/keystone/standalone` or
   `/var/lib/keystone/standalone`).
3. Keep `host.model_store.path` pointing at your existing weights directory so no models
   are re-downloaded.
4. Validate the file before starting:

```bash
keystone validate config ~/.config/keystone/standalone.yaml
```

If you use systemd drop-ins or shell profiles, rename every `CAPYCTL_*` environment
variable to `KEYSTONE_*` and switch the service user/group from `capyctl` to `keystone`
(ensuring the `keystone` user can read your existing model weights directory).

### Step 5 — Start Keystone, re-register engines, and re-deploy

Start Keystone (either directly or via `keystone-standalone.service`):

```bash
# Direct / foreground:
keystone start standalone

# Or user systemd service:
systemctl --user daemon-reload
systemctl --user enable --now keystone-standalone
```

Re-register your existing engine installations (your venvs and binaries are untouched):

```bash
keystone engine add ~/venvs/vllm --name vllm        # repeat for sglang, llamacpp, custom engines
keystone engine list
```

Re-create your deployments from your YAML files (or recipes from
[`shardiolabs/recipes`](https://github.com/shardiolabs/recipes)):

```bash
keystone deploy path/to/deployment.yaml
keystone start deployment <name> --wait
```

### Step 6 — Update clients, controllers, and coding agents

Keystone generates fresh credentials on first start:

- **API key & admin token:** read the new values from
  `~/.local/state/keystone/standalone/identity/credentials` (or
  `/var/lib/keystone/standalone/identity/credentials`), or create named keys with
  `keystone key create`.
- **OpenAI SDK clients:** update `api_key` (your `base_url` host/port stays the same if
  you kept the same inference bind address).
- **Custom engines & controllers:**
  - Any server or client reading `/v1/models` metadata, decision/extraction metrics, or
    video job objects must read `"keystone"` instead of `"capyctl"`.
  - Any video callback receiver verifying HMAC signatures must read
    `X-Keystone-Timestamp` and `X-Keystone-Signature` instead of `X-Capyctl-*`.
  - Management API endpoints (`/management/v1/*`) and request/response schemas are
    unchanged.
- **Coding agents (`pi`, `omp`, `opencode`):** remove the old `capyctl` provider entry if
  present and re-run `keystone harness` (see [Configure a coding agent](../guide/harnesses.md)).

---

## 2. Multi-machine migration (server + GPU hosts)

CapyCTL and Keystone roles cannot talk to each other (`0.4.0` hosts cannot connect to a
`0.5.0` server, and vice versa). Migrate the server and all hosts together:

1. **Record state on the old server:** save `capyctl list hosts --format json` and
   `capyctl list deployments --format json`, plus `capyctl engine list` on each host.
2. **Drain every host from the old server:**
   ```bash
   capyctl drain host <host-name> --wait
   ```
3. **Stop and disable the old units** on every host (`capyctl-host.service`) and then on
   the server (`capyctl-server.service`).
4. **Install Keystone `0.5.0`** on the server and every host:
   ```bash
   curl -fsSL https://labs.shardio.ai/keystone/install.sh | sh
   ```
5. **Port config files** from `/etc/capyctl/{server,host}.yaml` to
   `/etc/keystone/{server,host}.yaml` with fresh `/var/lib/keystone/...` state paths and
   your existing `model_store.path`. Validate each with `keystone validate config`.
6. **Start `keystone-server`**, then **re-enroll each GPU host** with a fresh join token
   (`keystone enroll` on the server, `keystone join host` on each host — see
   [Several machines](../guide/several-machines.md)).
7. **Re-register engines** on each host (`keystone engine add ...`), then **re-deploy**
   your models on the server.

---

## 3. Container deployments

If you embed or run Keystone inside a container:

1. Download `keystone-0.5.0-linux-<arch>.tar.gz` from
   `https://github.com/shardiolabs/keystone/releases/download/v0.5.0/` (verifying against
   the release `SHA256SUMS`) and install `bin/keystone` to `/usr/local/bin/keystone`.
2. Replace `CAPYCTL_*` environment variables with `KEYSTONE_*` (`KEYSTONE_STATE_DIR`,
   `KEYSTONE_CONFIG`, etc.).
3. Mount a **fresh** state directory for Keystone (for example `/var/lib/.../keystone`
   rather than reusing `/var/lib/.../capyctl`). Keep your weights volume mounted as-is.
4. Keep a fixed container `--hostname` for standalone containers so `host_name_changed`
   is not triggered across restarts (see [Running in a container](install.md#running-in-a-container)).

---

## 4. Verify and clean up

Once Keystone is serving requests cleanly:

```bash
keystone status
curl -fsSL -H "Authorization: Bearer $KEYSTONE_API_KEY" http://127.0.0.1:8443/v1/models
```

Only after you are satisfied and no longer need rollback to `0.4.0`, remove the old
CapyCTL files:

```bash
# User install cleanup (do NOT delete your model weights or engine venvs):
rm -f ~/.local/bin/capyctl
rm -rf ~/.config/capyctl ~/.local/state/capyctl ~/.local/share/capyctl
rm -f ~/.config/systemd/user/capyctl-*.service
systemctl --user daemon-reload

# System install cleanup (if applicable):
# sudo rm -f /usr/local/bin/capyctl /etc/systemd/system/capyctl-*.service
# sudo rm -rf /etc/capyctl /var/lib/capyctl
# sudo systemctl daemon-reload
```
