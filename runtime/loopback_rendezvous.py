"""Loopback-only engine rendezvous for single-rank launches.

SPEC §8.2: keystone controls bind addresses, private ports, distributed ranks and
rendezvous data. SPEC §9.1 / T21 (ADR 0012): every engine listener stays on
loopback. Found live 2026-09-23 (M08): SGLang 0.5.20's scheduler initialises
torch.distributed with `tcp://127.0.0.1:<nccl_port>`, and torch 2.13's TCPStore
server binds that port on every interface regardless of the host in the URL
(checked on host-a: `TCPStore("127.0.0.1", ...)` listens on `*:<port>`). The
store accepted a connection from another host. No bind address or port choice
fixes that, so a single-rank launch uses a file rendezvous instead, the same
FileStore vLLM already uses on CUDA (`get_file_store_init_method`), and opens
no rendezvous listener at all. Gloo and NCCL socket interfaces are pinned to
loopback so any group transport a single rank still opens stays local.

The entry calls `pin` before any engine import and `verify` immediately before
handing control to the engine. `pin` overwrites every rendezvous input keystone owns
and removes the ones it does not render, so an inherited value never wins; any
drift before `verify` refuses the launch.
This module imports nothing from an engine and opens no socket.
"""

import atexit
import os
import shutil
import tempfile

# Group transports: a single rank's gloo/NCCL groups bind loopback only.
_INTERFACE_ENV = {"GLOO_SOCKET_IFNAME": "lo", "NCCL_SOCKET_IFNAME": "lo"}
# SGLang 0.5.20 `_resolve_dist_init_method` (distributed/bootstrap.py) takes
# this override before `dist_init_addr` and the default TCP rendezvous.
SGLANG_OVERRIDE = "SGLANG_DISTRIBUTED_INIT_METHOD_OVERRIDE"
# Rendezvous inputs that would steer torch's `env://` store or vLLM's address
# resolution; keystone renders none of them, so they are removed.
_REMOVED = ("MASTER_ADDR", "MASTER_PORT", "HOST_IP")
# SPEC §8.2 / T21 (found live 2026-09-23): the host names each launch's
# directory inside its private root and removes it once the group is gone,
# because a signalled stop never runs this interpreter's exit handlers.
HOST_DIR = "KEYSTONE_RENDEZVOUS_DIR"
# Every rendezvous input keystone renders for either engine.
_OWNED = (*_INTERFACE_ENV, SGLANG_OVERRIDE, "VLLM_HOST_IP")


class RendezvousError(Exception):
    """Closed category; never carries environment values."""

    def __init__(self):
        super().__init__("loopback_rendezvous_failed")
        self.code = "loopback_rendezvous_failed"


def expected_environment(engine, store_dir=None):
    """The exact variables a single-rank launch of `engine` runs with."""
    expected = dict(_INTERFACE_ENV)
    if engine == "sglang":
        if type(store_dir) is not str or not os.path.isabs(store_dir):
            raise RendezvousError()
        expected[SGLANG_OVERRIDE] = "file://" + os.path.join(store_dir, "store")
    elif engine == "vllm":
        # vLLM's own TCP fallback (ROCm AITER, ray) resolves its address here.
        expected["VLLM_HOST_IP"] = "127.0.0.1"
    else:
        raise RendezvousError()
    return expected


def _host_named(path):
    """Create the host-named directory: absolute, fresh, 0700, in a private
    parent this user owns. Anything else refuses; nothing is reused."""
    if type(path) is not str or not os.path.isabs(path):
        raise OSError()
    parent = os.lstat(os.path.dirname(path))
    if (not os.path.isdir(os.path.dirname(path)) or os.path.islink(os.path.dirname(path))
            or parent.st_uid != os.geteuid() or parent.st_mode & 0o077):
        raise OSError()
    os.mkdir(path, 0o700)
    return path


def pin(engine, environ=None, make_dir=None, cleanup=True):
    """Set the loopback rendezvous for `engine`; returns what `verify` checks.

    SGLang gets a fresh owner-only (0700) directory for its file store: the
    one the host names in `KEYSTONE_RENDEZVOUS_DIR` (the host removes it once the
    group is gone), else a temporary one. Either is also removed at a normal
    interpreter exit. Inherited values of owned or removed inputs are
    replaced or dropped, never honoured.
    """
    environ = os.environ if environ is None else environ
    host_dir = environ.get(HOST_DIR)
    if make_dir is None and host_dir is not None:
        make_dir = lambda: _host_named(host_dir)  # noqa: E731
    for name in (*_OWNED, *_REMOVED):
        environ.pop(name, None)
    store_dir = None
    if engine == "sglang":
        try:
            store_dir = (make_dir or (lambda: tempfile.mkdtemp(prefix="keystone-rdzv-")))()
            if os.stat(store_dir).st_mode & 0o077:
                raise OSError()
        except OSError:
            raise RendezvousError() from None
        if cleanup:
            atexit.register(shutil.rmtree, store_dir, True)
    expected = expected_environment(engine, store_dir)
    environ.update(expected)
    return expected


def verify(expected, environ=None):
    """Recheck, right before the engine starts, that nothing changed."""
    environ = os.environ if environ is None else environ
    try:
        if not expected or any(environ.get(name) != value
                                for name, value in expected.items()):
            raise ValueError()
        if any(environ.get(name) != expected.get(name)
               for name in (*_OWNED, *_REMOVED)):
            raise ValueError()
    except Exception:
        raise RendezvousError() from None


# ADR 0028 §10 (R11): a multi-node group member. Keystone renders the member's own
# peer address (VLLM_HOST_IP or SGLANG_HOST_IP) and, when it resolved one, the
# interface holding that address as GLOO_SOCKET_IFNAME. Nothing else of the
# transport families is rendered or inherited: no NCCL_*, no MASTER_*, no other
# GLOO_*. The loopback pin above is never applied in group mode.
GROUP_IFNAME = "GLOO_SOCKET_IFNAME"
_GROUP_STRIPPED_PREFIXES = ("NCCL_", "MASTER_", "GLOO_")


def pin_group(environ, address_var, expected_ifname=None):
    """Strip inherited transport inputs for a group member.

    Every `NCCL_*`, `MASTER_*` and `GLOO_*` name is removed, except
    `GLOO_SOCKET_IFNAME` when Keystone rendered one (`expected_ifname`). The
    member's own address variable is left as rendered; `verify_group` checks it.
    """
    if type(address_var) is not str or not address_var:
        raise RendezvousError()
    for name in list(environ):
        if not name.startswith(_GROUP_STRIPPED_PREFIXES):
            continue
        if name == GROUP_IFNAME and expected_ifname is not None:
            continue
        environ.pop(name, None)
    # The generic host address input is never rendered for a group member.
    if address_var != "HOST_IP":
        environ.pop("HOST_IP", None)


def verify_group(environ, address_var, expected_address, expected_ifname=None):
    """Recheck, right before the engine starts, the group member's environment."""
    try:
        if type(expected_address) is not str or not expected_address:
            raise ValueError()
        if environ.get(address_var) != expected_address:
            raise ValueError()
        for name in environ:
            if name.startswith(("NCCL_", "MASTER_")):
                raise ValueError()
            if name.startswith("GLOO_") and name != GROUP_IFNAME:
                raise ValueError()
        if environ.get(GROUP_IFNAME) != expected_ifname:
            raise ValueError()
        if address_var != "HOST_IP" and "HOST_IP" in environ:
            raise ValueError()
    except Exception:
        raise RendezvousError() from None
