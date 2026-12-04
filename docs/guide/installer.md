# Installer options

Pass options to the installer after `sh -s --`:

```bash
curl -fsSL https://edurdias.github.io/capyctl/install.sh | sh -s -- --version v<version> --systemd standalone
```

| Option | What it does |
|---|---|
| `--version V` | Install release `V` (for example `v<version>`). Without it, the latest release. A release candidate is only installed when you name it. |
| `--system` | Install for every user: `/usr/local/bin/capyctl` and system units. Run it with `sudo`. |
| `--systemd ROLE` | Also install the systemd unit for `standalone`, `server` or `host`. The unit is not enabled or started. |
| `--repo OWNER/NAME` | Download from another GitHub repository. |
| `--uninstall` | Remove the binary and the units the installer wrote. State is kept. |

## The C library check

The release binaries are built for glibc 2.39 or newer. After it has verified
the download and before it places any file, the installer reads your C library
from `getconf GNU_LIBC_VERSION` (or `ldd --version` when that gives no answer)
and compares it with the versions the release records. It has three outcomes:

- **Refused.** Your glibc is older than the binary strictly needs, so the
  system's loader would refuse to start it, or the system is not glibc
  (Alpine and other musl systems). Nothing is installed, and the message names
  both versions, for example `this machine has glibc 2.31, and capyctl <version>
  needs glibc 2.39 or newer; refusing to install`.
- **Warning, installed.** Your glibc is older than the release was built for but
  new enough to start it, for example glibc 2.35 with an x86-64 release whose
  binary refers to a glibc 2.39 function only weakly. The loader then prints
  ``weak version `GLIBC_2.39' not found`` each time you run `capyctl`. This
  is not a supported setup; use glibc 2.39 or newer.
- **Installed.** Your glibc is 2.39 or newer.

If neither `getconf` nor `ldd` answers, the installer says so and goes on.
Releases before the check existed (0.2.1 and earlier) carry no versions to
compare; for them the installer runs the downloaded binary once before
placing it, and a machine that cannot start it is refused there, naming its C
library.

## Run standalone as a service

```bash
curl -fsSL https://edurdias.github.io/capyctl/install.sh | sh -s -- --systemd standalone
capyctl engine add ~/venvs/vllm
systemctl --user enable --now capyctl-standalone
loginctl enable-linger "$USER"    # keep it running after you log out
```

The service uses the same state, engines and `~/models` as `capyctl start
standalone` in your shell. To change a setting for the service, put its variable in
`~/.config/capyctl/standalone.env`, for example `CAPYCTL_MODELS_ROOT=/srv/models`
([settings](../operations/configuration.md)).

Stopping or restarting the service leaves running models alone; the next
start picks them up again.

## Private repository or mirror

The installer downloads with `curl` from the public release URL. For a
private repository it uses the GitHub CLI when `gh auth login` has been run,
or the GitHub API when `GITHUB_TOKEN` is set. To install from a mirror, set
`CAPYCTL_INSTALL_BASE_URL` to a directory holding the release files (`https://`
or `file://`) and pass `--version`.

Service users, hardening, backups and rollback are covered in the
[operations guide](../operations/install.md) in the repository.
