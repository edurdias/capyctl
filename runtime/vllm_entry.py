"""Protected vLLM startup boundary (ADR 0014 §6, owner decision Q11).

keystone launches `python vllm_entry.py serve <model> <reserved> --keystone-user-args
<typed, host-fixed and extra arguments>`. This entry:

1. refuses, before any engine import, user tokens that could load a
   configuration file (SPEC §8.2: a file would hide values), print help or a
   version and exit, or impersonate the marker;
2. parses the reserved block alone and the complete vector with vLLM's own
   parser (the `vllm serve` subcommand parser of the installed build), so
   abbreviations, underscores, `=value`, dotted JSON keys, negations and
   aliases resolve exactly as vLLM resolves them;
3. compares every reserved destination of the two results — the reserved set
   read from the destinations the installed parser itself defines, so a
   build that moved an option reserves the name it spells (ADR 0017 §2:
   vLLM 0.31.0 moved logging into the nested `--logging-config`); any
   difference, or a flat reserved name the parser does not define, is a
   closed `effective_args_mismatch` (ADR 0014 open issue 4: drift fails
   closed);
4. validates and runs the server in this process from the very namespace it
   checked, so nothing is parsed twice with different rules.

The guard middleware and development-mode environment are unchanged (ADR 0012):
keystone renders `--middleware keystone_vllm_guard.RequireEngineKey` in the reserved
block whenever sleep mode is on, and the key rides `VLLM_API_KEY`.

Engine multiprocessing may re-import this file as `__mp_main__`; the module
body therefore has no effects. Passing tests here are CPU fakes, never evidence
that a vLLM build serves a model.
"""

import dataclasses
import json
import os
import sys
import uuid

MARKER = "--keystone-user-args"
# ADR 0014 §8, SPEC §8.2: the deployment's own extra arguments follow this
# second marker (typed and host-fixed arguments precede it), so the entry can
# gate exactly the destinations they set, as vLLM's parser resolved them.
EXTRA_MARKER = "--keystone-extra-args"

# ADR 0014 §3: vLLM 0.29.0 and 0.30.0 parser destinations keystone owns. Names were read from
# the installed build (vllm/engine/arg_utils.py, vllm/entrypoints/launchers/
# cli_args.py). `--device`, `--swap-space` and `--disable-log-requests` no
# longer exist in 0.29.0 or 0.30.0; the parser itself refuses them as unknown.
RESERVED = (
    "model_tag", "model", "host", "port", "uds", "root_path", "api_key", "middleware",
    "served_model_name", "tensor_parallel_size", "pipeline_parallel_size",
    "gpu_memory_utilization", "cpu_offload_gb", "kv_cache_memory_bytes",
    "enable_sleep_mode", "disable_log_stats",
    # SPEC §13.3 (amended 2026-10-08; owner decision 2026-10-20): request and
    # output logging are rendered off (`--no-enable-log-requests`,
    # `--no-enable-log-outputs`; both defined in 0.29.0, 0.30.0 and 0.31.0), so
    # no prompt or completion reaches the engine log.
    "enable_log_requests", "enable_log_outputs",
    # SPEC §17 (owner decision 2026-10-09): always rendered on (per-request
    # `metrics` on each response; FrontendArgs in 0.29.0 and 0.30.0).
    "enable_per_request_metrics",
    "uvicorn_log_level", "disable_uvicorn_access_log",
    "distributed_executor_backend", "headless", "api_server_count", "revision",
    "code_revision", "enable_ssl_refresh", "config", "grpc",
    # ADR 0036 §2: keystone renders `--runner pooling` on an embeddings
    # deployment and nothing on any other; vLLM picks the conversion itself.
    # Both are defined in 0.29.0 through 0.32.0.
    "runner", "convert",
)
# SPEC §8.2 / T21: multi-node rendezvous (0.26+ `ParallelConfig`). Compared
# whenever the installed parser defines them; unlike RESERVED, a build without
# them is not drift, since no argument can then reach them.
# vLLM 0.30 scale-out (extra serving routes) is reserved the same way, and so is
# vLLM 0.32.0's `--grpc-port` (a second, gRPC listener beside HTTP,
# entrypoints/launchers/cli_args.py `FrontendArgs.grpc_port`).
# ADR 0037 §7 (owner decision 2026-10-27, question 7): vLLM's tracing
# destinations (`ObservabilityConfig`, 0.29.0 to 0.32.0) are Keystone's. A
# traced launch renders `--otlp-traces-endpoint` in the reserved block; the full
# parse must resolve both to what the reserved block alone resolved, so an
# extra or host-fixed argument naming either is refused whatever the host
# approves. `--collect-detailed-traces` is never rendered.
# SPEC §8.2 / T21: 0.33.0 adds a pluggable sleep backend and watchdog stack
# dumps. Keep the built-in allocator and no dump path on parsers defining them.
RESERVED_IF_PRESENT = ("nnodes", "node_rank", "master_addr", "master_port",
                       "enable_scale_out", "grpc_port",
                       "otlp_traces_endpoint", "collect_detailed_traces",
                       "sleep_mode_backend", "watchdog_config",
                       # ADR 0018 amendment A5 / T21: vLLM 0.34.0 controls.
                       "headless_client_handshake_address",
                       "enable_extensible_kv_cache", "checkpoint_prepare_on_startup",
                       # ADR 0018 amendment A6 / T21: vLLM 0.35.0 controls.
                       "tokens_only", "mm_tensor_refs_config",
                       "mm_shm_cache_buffer_name")
# ADR 0017 §2 (version skew): vLLM 0.31.0 moved logging into the nested
# `--logging-config` dotted config (vllm/config/logging.py, `LoggingConfig`:
# log_level, configure_logging, pylogging_config_file). The serve parser
# defines the whole surface on one destination, `logging_config` — the
# `--logging-config` JSON and every `--logging-config.<field>` resolve to
# it — beside legacy flat `--log-level` and `--log-config-file` overrides,
# each an argparse SUPPRESS destination: absent from a namespace until a
# token sets it. vLLM 0.35.0 removes `--log-config-file` (#67679; ADR 0018
# amendment A6), keeping `logging_config` and `log_level`. Each name is
# reserved where the installed parser defines it; `LOGGING_DESTINATIONS`
# still requires at least one of the old or nested logging config surfaces.
RESERVED_IF_DEFINED = ("log_config_file", "logging_config", "log_level")
LOGGING_DESTINATIONS = ("log_config_file", "logging_config")
# ADR 0014 §2: destinations the typed fields render (engine_policy.rs
# VLLM_TYPED_OPTIONS); an extra argument may not restate or reverse them.
TYPED = ("dtype", "quantization", "kv_cache_dtype", "max_model_len", "max_num_seqs",
         "enforce_eager", "language_model_only", "trust_remote_code", "block_size",
         "max_num_batched_tokens", "safetensors_load_strategy")
# Whole families, matched on every destination the parser defines.
RESERVED_FAMILIES = ("ssl_", "data_parallel_")
# ADR 0014 §4: reserved while sleep mode is on, where keystone always renders
# the loader (`eager` unless the deployment chose another, amended 2026-10-07).
SLEEP_RESERVED = ("safetensors_load_strategy",)

_CODES = frozenset({"invalid_launch_arguments", "config_file_refused",
                    "invalid_arguments", "effective_args_mismatch", "startup_error",
                    # ADR 0008 (owner decision 2026-09-23): a launch with sleep
                    # mode on needs the development routes and destinations
                    # deep parking drives; an installation without them is
                    # refused deep parking only (engine_capabilities.py).
                    "capability_missing:deep_park",
                    # SPEC §8.2 / T21: loopback-only single-rank rendezvous
                    # (loopback_rendezvous.py).
                    "loopback_rendezvous_failed",
                    # ADR 0014 §8: an unapproved sensitive destination, or a
                    # malformed approvals document.
                    "sensitive_option_refused", "invalid_extra_approvals",
                    # ADR 0012 / T21: an installed plugin that is not vLLM's own.
                    "plugin_refused"})


# ADR 0028 §10: the multi-node destinations a group member's rendered vector
# must resolve to, exactly as Keystone rendered them (`KEYSTONE_GROUP_EXPECTED`).
GROUP_MODE = "KEYSTONE_GROUP_MODE"
GROUP_EXPECTED = "KEYSTONE_GROUP_EXPECTED"
GROUP_DESTS = ("nnodes", "node_rank", "master_addr", "master_port", "headless",
               "distributed_executor_backend", "tensor_parallel_size",
               "pipeline_parallel_size")
_GROUP_CODES = frozenset("group_drift:" + dest for dest in GROUP_DESTS)

# ADR 0035 §4: one model on several GPUs of this host is a single-host launch,
# never a group. Its rendered tensor-parallel shape and the GPUs its namespace
# was narrowed to (`KEYSTONE_TP_EXPECTED`, adapters' vllm/args.rs) must be what
# vLLM's own parse resolved and what the process inherited, or the launch is
# refused `tp_drift:<field>`, as a group member's are `group_drift:<field>`.
TP_EXPECTED = "KEYSTONE_TP_EXPECTED"
TP_DESTS = ("tensor_parallel_size", "pipeline_parallel_size", "data_parallel_size",
            "distributed_executor_backend")
_TP_CODES = frozenset("tp_drift:" + field for field in (*TP_DESTS, "devices"))


class LaunchError(Exception):
    """Closed, public failure category; never retains argument values."""

    def __init__(self, code):
        self.code = (code if code in _CODES or code in _GROUP_CODES or code in _TP_CODES
                     else "startup_error")
        super().__init__(self.code)


def split_argv(argv):
    """The rendered reserved block and the user block, split at the marker."""
    if (type(argv) not in (list, tuple) or len(argv) < 3
            or any(type(token) is not str for token in argv)
            or argv[0] != "serve" or argv[1].startswith("-")
            or argv.count(MARKER) != 1):
        raise LaunchError("invalid_launch_arguments")
    index = argv.index(MARKER)
    return list(argv[:index]), list(argv[index + 1:])


def split_user(user):
    """The typed and host-fixed arguments, and the deployment's extras."""
    count = user.count(EXTRA_MARKER)
    if count > 1:
        raise LaunchError("invalid_launch_arguments")
    if count == 0:
        return list(user), []
    index = user.index(EXTRA_MARKER)
    return list(user[:index]), list(user[index + 1:])


def _option_name(token):
    return token.split("=", 1)[0].split(".", 1)[0].lower().replace("_", "-")


def check_user_tokens(user):
    """Refusals that must happen before vLLM's parser ever sees the tokens.

    vLLM's FlexibleArgumentParser reads a `--config` file inside parse_args,
    so it is refused here in any spelling that could reach it: the exact
    option, `=value`, underscores, or an abbreviation argparse would expand.
    Help and version would exit successfully without serving.
    """
    for token in user:
        if not token.startswith("-") or token == "-":
            continue
        name = _option_name(token)
        if name.startswith("--keystone-"):
            raise LaunchError("invalid_launch_arguments")
        if len(name) > 2 and "--config".startswith(name) or name == "--config":
            raise LaunchError("config_file_refused")
        if name in ("-h", "--help", "-v", "--version") or name.startswith("--help"):
            raise LaunchError("invalid_launch_arguments")


def _parse(parser, argv):
    try:
        return parser.parse_args(list(argv))
    except BaseException:
        # argparse exits through SystemExit; its usage text is the engine's
        # own and names options, not credentials (the key rides the env).
        raise LaunchError("invalid_arguments") from None


def _parser_destinations(parser):
    """Every destination the installed parser's own argparse tree defines,
    subparsers included (engine_capabilities.parser_destinations)."""
    return _capabilities().parser_destinations(parser)


def reserved_destinations(defined, sleep_mode):
    """ADR 0014 §3: the parser destinations keystone owns on the installed build.

    Version-skew aware (ADR 0017 §2): `defined` is every destination the
    installed parser's own argparse tree defines, so a build that moved an
    option reserves the name it spells. The flat RESERVED names are returned
    unconditionally (a build that defines none of them is refused by
    `check_reserved`, never silently unreserved); an if-present or if-defined
    name is reserved only where defined; a family reserves every defined
    destination that starts with it.
    """
    names = set(RESERVED)
    names.update(name for name in defined if name.startswith(RESERVED_FAMILIES))
    names.update(name for name in RESERVED_IF_PRESENT if name in defined)
    names.update(name for name in RESERVED_IF_DEFINED if name in defined)
    if sleep_mode:
        names.update(SLEEP_RESERVED)
    return sorted(names)


def _scale_out_disable_option(parser):
    """The serve parser's negative switch for `--enable-scale-out`, if defined.

    ADR 0018 amendment A6 / T21: vLLM 0.35.0 defaults `enable_scale_out` to
    `VLLM_SERVER_DEV_MODE` (#66478). Parking launches set that variable to 1,
    so the entry turns scale-out off explicitly on any parser that defines it.
    """
    stack = [parser]
    while stack:
        current = stack.pop()
        option_actions = getattr(current, "_option_string_actions", {})
        for flag in ("--disable-scale-out", "--no-enable-scale-out"):
            action = option_actions.get(flag)
            if action is not None and getattr(action, "dest", None) == "enable_scale_out":
                return flag
        for action in getattr(current, "_actions", ()):
            choices = getattr(action, "choices", None)
            if isinstance(choices, dict):
                stack.extend(value for value in choices.values() if hasattr(value, "_actions"))
    return None


def check_reserved(expected, actual, defined):
    """Every reserved destination keeps the value keystone rendered, exactly.

    A destination the installed parser defines with an argparse SUPPRESS
    default (vLLM 0.31.0's nested logging surface) is absent from a namespace
    until a token sets it: both parses leaving it absent is agreement;
    either one alone, any value difference, or a flat reserved name the
    parser does not define (ADR 0014 open issue 4) is closed drift.
    """
    sleep_mode = getattr(expected, "enable_sleep_mode", None)
    if type(sleep_mode) is not bool:
        raise LaunchError("effective_args_mismatch")
    if not any(name in defined for name in LOGGING_DESTINATIONS):
        raise LaunchError("effective_args_mismatch")
    missing = object()
    for name in reserved_destinations(defined, sleep_mode):
        if name in RESERVED and name not in defined:
            raise LaunchError("effective_args_mismatch")
        want = getattr(expected, name, missing)
        have = getattr(actual, name, missing)
        if (want is missing) != (have is missing):
            raise LaunchError("effective_args_mismatch")
        if want is not missing and (type(want) is not type(have) or want != have):
            raise LaunchError("effective_args_mismatch")
    if "enable_scale_out" in defined and getattr(actual, "enable_scale_out", False) is not False:
        raise LaunchError("effective_args_mismatch")


def _policy():
    try:
        from . import extra_args_policy
    except ImportError:
        # Run as a script from the runtime directory, which is then sys.path[0].
        import extra_args_policy
    return extra_args_policy


# vLLM 0.32.0's `KVTransferConfig` draws a random `engine_id` (uuid4) on every
# parse that leaves it unset, so two parses of Keystone's own rendered
# `--kv-transfer-config` (ADR 0033 §4) differ in that field alone.
PER_PARSE_RANDOM = {"kv_transfer_config": ("engine_id",)}


def _is_uuid(value):
    if type(value) is not str:
        return False
    try:
        return str(uuid.UUID(value)) == value
    except ValueError:
        return False


def _config_fields(value):
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {f.name: getattr(value, f.name, None) for f in dataclasses.fields(value)}
    if hasattr(value, "__dict__"):
        return dict(vars(value))
    return None


def same_resolution(name, before, after):
    """Two parses resolved `name` to the same value.

    Only a field vLLM fills at random on every parse is set aside, and only
    while both parses hold a canonical UUID there; an extra that names any
    value of it, or changes any other field, still differs.
    """
    if type(before) is not type(after):
        return False
    if before == after:
        return True
    random_fields = PER_PARSE_RANDOM.get(name)
    if not random_fields:
        return False
    want, have = _config_fields(before), _config_fields(after)
    if want is None or have is None or want.keys() != have.keys():
        return False
    for field in random_fields:
        if not (_is_uuid(want.pop(field, None)) and _is_uuid(have.pop(field, None))):
            return False
    return want == have


def check_extra(base, actual, approvals, checkpoint):
    """ADR 0014 §2, §8: what the extras changed, as vLLM resolved it.

    The destinations whose value differs between the typed-and-fixed parse and
    the full parse are exactly the ones the deployment's extras set. None may
    be a typed field; a sensitive one needs the host's named approval.
    """
    policy = _policy()
    missing = object()
    supplied = {}
    for name, value in vars(actual).items():
        before = getattr(base, name, missing)
        if before is missing or not same_resolution(name, before, value):
            supplied[name] = value
    if any(name in TYPED for name in supplied):
        raise LaunchError("effective_args_mismatch")
    try:
        policy.check("vllm", supplied, approvals, checkpoint)
    except policy.Refused:
        raise LaunchError("sensitive_option_refused") from None


def resolve(argv, parser, approvals=None):
    """Parse with the installed parser and return the checked namespace."""
    policy = _policy()
    if approvals is None:
        approvals = policy.parse_approvals(None)
    reserved, user = split_argv(argv)
    fixed, extra = split_user(user)
    check_user_tokens(fixed)
    check_user_tokens(extra)
    defined = _parser_destinations(parser)
    effective_reserved = list(reserved)
    if "enable_scale_out" in defined:
        disable_scale_out = _scale_out_disable_option(parser)
        if disable_scale_out is not None:
            effective_reserved.append(disable_scale_out)
    expected = _parse(parser, effective_reserved)
    base = _parse(parser, effective_reserved + fixed)
    actual = _parse(parser, effective_reserved + fixed + extra)
    check_reserved(expected, base, defined)
    check_reserved(expected, actual, defined)
    check_extra(base, actual, approvals, argv[1])
    # ADR 0014 §8 / T21: trust_remote_code runs checkpoint code; the host's
    # approval is rechecked here, not only at deploy time.
    if getattr(actual, "trust_remote_code", False) is True and not approvals.trust_remote_code:
        raise LaunchError("sensitive_option_refused")
    return actual


def check_group(expected, namespace):
    """ADR 0028 §10: every multi-node destination keeps the rendered value.

    `expected` is the decoded `KEYSTONE_GROUP_EXPECTED` object; a destination it
    lacks, or one the parse resolved differently (value or type), is
    `group_drift:<dest>`.
    """
    missing = object()
    for dest in GROUP_DESTS:
        want = expected.get(dest, missing) if type(expected) is dict else missing
        have = getattr(namespace, dest, missing)
        if want is missing or have is missing or type(want) is not type(have) or want != have:
            raise LaunchError("group_drift:" + dest)


def check_tp(expected, namespace, environ):
    """ADR 0035 §4: a launch on several GPUs keeps its frozen plan's shape.

    `expected` is the decoded `KEYSTONE_TP_EXPECTED` object: every destination
    of TP_DESTS must be what vLLM's parse resolved, exactly (value and type),
    and the inherited `CUDA_VISIBLE_DEVICES` must list exactly its `devices`,
    one per rank in rank order (with `CUDA_DEVICE_ORDER` when it names one).
    A destination it lacks or the parse resolved differently is
    `tp_drift:<dest>`; any other device namespace is `tp_drift:devices`.
    """
    missing = object()
    for dest in TP_DESTS:
        want = expected.get(dest, missing)
        have = getattr(namespace, dest, missing)
        if want is missing or have is missing or type(want) is not type(have) or want != have:
            raise LaunchError("tp_drift:" + dest)
    devices = expected.get("devices")
    order = expected.get("cuda_device_order")
    size = expected["tensor_parallel_size"]
    visible = environ.get("CUDA_VISIBLE_DEVICES")
    if (type(devices) is not list or len(devices) != size or size < 2
            or any(type(device) is not str or not device for device in devices)
            or len(set(devices)) != len(devices)
            or type(visible) is not str or visible.split(",") != devices
            or (order is not None and environ.get("CUDA_DEVICE_ORDER") != order)):
        raise LaunchError("tp_drift:devices")


def _tp_expected():
    """The rendered tensor-parallel payload, removed so no engine child
    inherits it; None for a launch on one GPU."""
    raw = os.environ.pop(TP_EXPECTED, None)
    if raw is None:
        return None
    try:
        expected = json.loads(raw)
    except ValueError:
        expected = None
    if type(expected) is not dict:
        raise LaunchError("invalid_launch_arguments")
    return expected


def _group_expected():
    """The rendered group payload, removed so no engine child inherits it."""
    raw = os.environ.pop(GROUP_EXPECTED, None)
    try:
        expected = json.loads(raw) if type(raw) is str else None
    except ValueError:
        expected = None
    if type(expected) is not dict:
        raise LaunchError("invalid_launch_arguments")
    ifname = expected.get("gloo_socket_ifname")
    if ifname is not None and (type(ifname) is not str or not ifname):
        raise LaunchError("invalid_launch_arguments")
    return expected


def check_plugins(entry_points=None):
    """ADR 0012 / T21: refuse any installed vLLM plugin that is not vLLM's own.

    Plugins run code when vLLM imports them. keystone also pins VLLM_PLUGINS to the
    empty list so none loads; an installation carrying a foreign one is refused
    before any engine import rather than trusted to that pin alone.
    """
    if entry_points is None:
        import importlib.metadata
        entry_points = importlib.metadata.entry_points
    try:
        points = list(entry_points())
    except Exception:
        raise LaunchError("plugin_refused") from None
    for point in points:
        group = getattr(point, "group", "")
        if type(group) is not str or not group.startswith("vllm."):
            continue
        dist = getattr(point, "dist", None)
        try:
            name = dist.metadata["Name"] if dist is not None else None
        except Exception:
            name = None
        if type(name) is not str or name.lower().replace("_", "-") != "vllm":
            raise LaunchError("plugin_refused")


class InstalledVllm:
    """The installed build's own `vllm serve` parser and server (0.29.0 to 0.33.0).

    Mirrors vllm/entrypoints/cli/main.py for the serve subcommand only:
    environment setup, a FlexibleArgumentParser with the serve subparser,
    the subcommand's validation, then its dispatch in this process.
    """

    def __init__(self):
        from vllm.entrypoints.cli import serve
        from vllm.utils.argparse_utils import FlexibleArgumentParser
        # ADR 0017 §2 (version skew): vLLM 0.33.0 moved `cli_env_setup` to
        # vllm.entrypoints.common.startup; 0.29.0 to 0.32.0 keep it in
        # vllm.entrypoints.serve.utils.api_utils, and no build has both.
        try:
            from vllm.entrypoints.common.startup import cli_env_setup
        except ImportError:
            from vllm.entrypoints.serve.utils.api_utils import cli_env_setup
        self._serve = serve
        self._env_setup = cli_env_setup
        self._parser_class = FlexibleArgumentParser
        self._command = None

    def env_setup(self):
        self._env_setup()

    def parser(self):
        parser = self._parser_class(description="vLLM CLI")
        subparsers = parser.add_subparsers(required=False, dest="subparser")
        self._command = self._serve.ServeSubcommand()
        self._command.subparser_init(subparsers).set_defaults(
            dispatch_function=self._command.cmd)
        return parser

    def validate(self, args):
        self._command.validate(args)

    def run(self, args):
        args.dispatch_function(args)

    def import_module(self, name):
        """The capability probes' importer (engine_capabilities.py)."""
        import importlib
        return importlib.import_module(name)


def _capabilities():
    try:
        from . import engine_capabilities
    except ImportError:
        # Run as a script from the runtime directory, which is then sys.path[0].
        import engine_capabilities
    return engine_capabilities


def check_deep_park(args, parser, runtime):
    """ADR 0008: a sleep-mode launch needs the shapes deep parking drives.

    Probed by shape on this installation, never by file hashes: the sleep and
    middleware destinations and the sleep, wake, collective RPC and prefix
    cache routes. Without them only deep parking is refused; the same
    deployment declared `restart_only` renders no sleep mode and serves.
    """
    if getattr(args, "enable_sleep_mode", None) is not True:
        return
    capabilities = _capabilities()
    missing = capabilities.vllm_deep_park(capabilities.parser_destinations(parser),
                                          runtime.import_module)
    if missing:
        raise LaunchError("capability_missing:deep_park")


def _rendezvous():
    try:
        from . import loopback_rendezvous
    except ImportError:
        # Run as a script from the runtime directory, which is then sys.path[0].
        import loopback_rendezvous
    return loopback_rendezvous


def _hint(code):
    if code.startswith("capability_missing:"):
        return (" (this vLLM installation lacks what parking (deep or host_backed)"
                " needs; declare residency restart_only, or use a build that provides it)")
    return ""


def main(argv=None, runtime=None, stderr=None):
    """Closed refusal status before serving; the engine owns its own failures."""
    stderr = sys.stderr if stderr is None else stderr
    argv = sys.argv[1:] if argv is None else argv
    rendezvous = _rendezvous()
    try:
        # Cheap refusals first: nothing is imported for a refused vector.
        _, user = split_argv(argv)
        fixed, extra = split_user(user)
        check_user_tokens(fixed)
        check_user_tokens(extra)
        # ADR 0014 §8: the host's approvals, read and removed before anything
        # else so no engine child inherits them.
        policy = _policy()
        try:
            approvals = policy.approvals_from_environment()
        except policy.Refused:
            raise LaunchError("invalid_extra_approvals") from None
        # ADR 0012 / T21: no plugin loads; a foreign one refuses the launch.
        os.environ["VLLM_PLUGINS"] = ""
        if runtime is None:
            check_plugins()
        # ADR 0028 §10: a group member keeps its rendered own address and gloo
        # interface; every other inherited transport input is stripped. The
        # loopback pin below is single-rank only (T39).
        group = os.environ.get(GROUP_MODE) == "1"
        # ADR 0035 §4, §12: a launch on several GPUs of this host is never a
        # group; it keeps the single-host loopback pin below.
        expected_tp = _tp_expected()
        if group and expected_tp is not None:
            raise LaunchError("invalid_launch_arguments")
        if group:
            expected_group = _group_expected()
            group_ifname = expected_group.get("gloo_socket_ifname")
            group_address = os.environ.get("VLLM_HOST_IP")
            try:
                rendezvous.pin_group(os.environ, "VLLM_HOST_IP", group_ifname)
            except rendezvous.RendezvousError:
                raise LaunchError("loopback_rendezvous_failed") from None
        else:
            # SPEC §8.2 / T21: vLLM already rendezvouses through a file store on
            # CUDA; its TCP fallback address and group transports are pinned to
            # loopback before any engine import reads them.
            try:
                pinned = rendezvous.pin("vllm")
            except rendezvous.RendezvousError:
                raise LaunchError("loopback_rendezvous_failed") from None
        runtime = InstalledVllm() if runtime is None else runtime
        runtime.env_setup()
        parser = runtime.parser()
        args = resolve(argv, parser, approvals)
        try:
            runtime.validate(args)
        except Exception:
            raise LaunchError("invalid_arguments") from None
        check_deep_park(args, parser, runtime)
        if group:
            check_group(expected_group, args)
        if expected_tp is not None:
            check_tp(expected_tp, args, os.environ)
        try:
            if group:
                rendezvous.verify_group(os.environ, "VLLM_HOST_IP", group_address,
                                        group_ifname)
            else:
                rendezvous.verify(pinned)
        except rendezvous.RendezvousError:
            raise LaunchError("loopback_rendezvous_failed") from None
    except LaunchError as error:
        stderr.write("vllm_startup_failed: " + error.code + _hint(error.code) + "\n")
        return 1
    except Exception:
        stderr.write("vllm_startup_failed: startup_error\n")
        return 1
    runtime.run(args)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
