"""CPU-only ServerArgs mapping tests; constructors below never import SGLang."""

import argparse
from dataclasses import replace
import importlib
import os
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

from runtime import sglang_entry as entry
from runtime import sglang_server_args as mapping
from test_sglang_entry import LaunchFixture, group_public, public_settings

GIB = 1 << 30
# A 128 GiB unified-memory baseline: the fixture's 8 GiB static share is 0.0625.
AVAILABLE = 128 * GIB


class SyntheticArgs(SimpleNamespace):
    """Stands in for 0.5.20 ServerArgs: raw until resolve_once, then resolved."""

    __struct_fields__ = ()  # replaced per class below

    def resolve_once(self):
        self.cuda_graph_config = SimpleNamespace(**{
            phase: SimpleNamespace(
                backend="disabled" if getattr(self, "disable_" + phase + "_cuda_graph", False)
                else "full")
            for phase in ("prefill", "decode")})

    def resolved_dict(self):
        result = vars(self).copy()
        result["cuda_graph_config"] = {
            phase: {"backend": getattr(self.cuda_graph_config, phase).backend}
            for phase in ("prefill", "decode")}
        return result

    @staticmethod
    def add_cli_args(parser):
        # A small slice of the installed parser: field-derived long options,
        # one alias, one deprecated non-field switch and the config option.
        parser.add_argument("--model-path", "--model", dest="model_path", required=True)
        parser.add_argument("--host", default="127.0.0.1")
        parser.add_argument("--port", type=int, default=30000)
        parser.add_argument("--tp-size", "--tensor-parallel-size", dest="tp_size",
                            type=int, default=1)
        parser.add_argument("--mem-fraction-static", type=float, default=None)
        parser.add_argument("--enable-metrics", action="store_true")
        parser.add_argument("--enable-cache-report", action="store_true")
        parser.add_argument("--ssl-keyfile", default=None)
        parser.add_argument("--dtype", default="auto")
        parser.add_argument("--context-length", type=int, default=None)
        parser.add_argument("--reasoning-parser", default=None)
        parser.add_argument("--detokenizer-worker-num", type=int, default=1)
        parser.add_argument("--schedule-policy", default="fcfs")
        parser.add_argument("--config", type=str)
        parser.add_argument("--disable-cuda-graph", action="store_true")
        parser.add_argument("--enable-flashinfer-allreduce-fusion", action="store_true")
        # Sensitive shapes the installed 0.5.20 parser declares.
        parser.add_argument("--engine-info-bootstrap-port", type=int, default=None)
        parser.add_argument("--decoupled-spec-bind-endpoint", default=None)
        parser.add_argument("--chat-template", default=None)
        parser.add_argument("--max-mamba-cache-size", type=int, default=None)
        parser.add_argument("--mamba-full-memory-ratio", type=float, default=None)
        parser.add_argument("--speculative-draft-model-path", default=None)
        # SPEC §8.2, T21: dump destinations (0.5.21 and 0.5.22).
        parser.add_argument("--watermark-config", default=None)
        parser.add_argument("--debug-tensor-dump-output-folder", default=None)
        parser.add_argument("--debug-tensor-dump-layers", type=int, nargs="+", default=None)
        parser.add_argument("--msprobe-dump-config", default=None)
        parser.add_argument("--export-metrics-to-file", action="store_true")
        parser.add_argument("--export-metrics-to-file-dir", default=None)
        parser.add_argument("--spec-trace-dir", default=None)
        # ADR 0036 §2: the embedding-server switch.
        parser.add_argument("--is-embedding", action="store_true")
        # ADR 0037 §7: tracing (0.5.22 arg_groups/fields/observability.py).
        parser.add_argument("--enable-trace", action="store_true")
        parser.add_argument("--otlp-traces-endpoint", default="localhost:4317")
        parser.add_argument("--otlp-service-name", default="sglang")
        parser.add_argument("--trace-modules", default="request")
        # ADR 0017 §2: newer native destinations and their alias spellings.
        parser.add_argument("--attn-dp-size", "--attention-data-parallel-size",
                            dest="attn_dp_size", type=int)
        parser.add_argument("--grpc-mode", action="store_true")
        parser.add_argument("--grpc-port", type=int)
        parser.add_argument("--sidecar")
        parser.add_argument("--sidecar-args")
        parser.add_argument("--gated-launch-port", type=int)
        parser.add_argument("--enable-http-worker-reuseport", action="store_true")
        parser.add_argument("--weight-cache-mode")
        parser.add_argument("--weight-cache-socket")
        parser.add_argument("--enable-unified-cache-external-linker", action="store_true")
        parser.add_argument("--unified-cache-external-linker-backend", default="mooncake")
        parser.add_argument("--unified-cache-external-linker-config", default=None)


SyntheticArgs.__struct_fields__ = tuple(mapping._RESERVED_CONSTANT) + (
    "model_path", "host", "port", "tp_size", "mem_fraction_static", "enable_metrics",
    "enable_cache_report",
    "ssl_keyfile", "dtype", "context_length", "reasoning_parser",
    "detokenizer_worker_num", "schedule_policy", "disable_cuda_graph",
    "engine_info_bootstrap_port", "decoupled_spec_bind_endpoint", "chat_template",
    "max_mamba_cache_size", "mamba_full_memory_ratio", "speculative_draft_model_path",
    "watermark_config", "debug_tensor_dump_output_folder", "debug_tensor_dump_layers",
    "msprobe_dump_config", "export_metrics_to_file", "export_metrics_to_file_dir",
    "spec_trace_dir", "enable_trace", "otlp_traces_endpoint", "otlp_service_name",
    "trace_modules")


class NewLayoutArgs(SyntheticArgs):
    """ADR 0017 §2: replacement fields, without removed constructor names."""

    __struct_fields__ = tuple(
        name for name in SyntheticArgs.__struct_fields__
        if name not in ("enable_dp_attention", "smg_grpc_mode",
                        "smg_http_sidecar_port")) + ("attn_dp_size",)


def synthetic_constructor(**kwargs):
    # 0.5.20 keeps constructor inputs raw until resolve_once is called.
    return SyntheticArgs(**kwargs)


synthetic_constructor.add_cli_args = SyntheticArgs.add_cli_args
synthetic_constructor.__struct_fields__ = SyntheticArgs.__struct_fields__


def construct(spec, placement, constructor=synthetic_constructor):
    if not hasattr(constructor, "__struct_fields__"):
        constructor.__struct_fields__ = SyntheticArgs.__struct_fields__
    return mapping.construct_server_args(spec, placement, constructor, AVAILABLE)


class MappingTests(LaunchFixture, unittest.TestCase):
    def placement(self, **changes):
        observation = mapping.ObservedPlacement(
            binding_id=self.public["binding_id"], incarnation=self.public["incarnation"],
            host_id="host-a", hardware_fingerprint="hardware-v1",
            device_id="gpu0", memory_domain="uma", physical_gpu_uuid="GPU-selected",
            cuda_visible_uuids=("GPU-other", "GPU-selected"), cuda_index=1)
        return replace(observation, **changes)

    def spec_with(self, **settings):
        self.public["settings"].update(settings)
        return self.build()

    # T52: fixed share is identical at different startup availability.
    def test_fixed_memory_share_is_exact_and_keeps_flag_reserved(self):
        memory = self.public["settings"]["memory"]
        ceiling = (AVAILABLE * 8123456789 + 9999999999) // 10000000000
        memory.update(request_bytes=ceiling, static_bytes=ceiling, margin_bytes=0,
                      share={"units": 8123456789, "total_bytes": AVAILABLE})
        spec = self.build()
        for available in (AVAILABLE, AVAILABLE * 9 // 10):
            with mock.patch("builtins.open", mock.mock_open(
                    read_data=("MemTotal: %d kB\n" % (AVAILABLE // 1024)).encode())):
                result = mapping.construct_server_args(
                    spec, self.placement(), synthetic_constructor, available)
            self.assertEqual(result._native.mem_fraction_static, 0.8123456789)
        self.public["settings"]["extra_args"] = ["--mem-fraction-static", "0.5"]
        with self.assertRaises(mapping.ServerArgsError):
            mapping.construct_server_args(
                self.build(), self.placement(), synthetic_constructor, AVAILABLE)

    # T52 / ADR 0014 A25: the declared startup charge may be below f * T;
    # neither it nor lower startup availability renormalizes the native share.
    def test_declared_fixed_share_peak_keeps_exact_fraction(self):
        total, peak = 130662936576, 95563022336
        memory = self.public["settings"]["memory"]
        memory.update(request_bytes=peak, static_bytes=peak, margin_bytes=0,
                      declared_peak_bytes=peak,
                      share={"units": 7800000000, "total_bytes": total})
        spec = self.build()
        for available in (total // 2, total // 3):
            with self.subTest(available=available), mock.patch(
                    "builtins.open", mock.mock_open(
                        read_data=("MemTotal: %d kB\n" % (total // 1024)).encode())):
                checked = mapping.construct_server_args(
                    spec, self.placement(), synthetic_constructor, available)
                self.assertEqual(checked._native.mem_fraction_static, 0.78)
                checked.revalidate()
                checked._native.mem_fraction_static = 0.77
                with self.assertRaisesRegex(
                        mapping.ServerArgsError, "effective_args_mismatch"):
                    checked.revalidate()

    # T52: a declared charge changes no ownership rule, including aliases.
    def test_declared_fixed_share_peak_refuses_raw_fraction_overrides(self):
        memory = self.public["settings"]["memory"]
        peak = AVAILABLE // 2
        memory.update(request_bytes=peak, static_bytes=peak, margin_bytes=0,
                      declared_peak_bytes=peak,
                      share={"units": 7800000000, "total_bytes": AVAILABLE})
        for extra in (["--mem-fraction-static", "0.5"],
                      ["--mem-fraction-static=0.5"], ["--mem-frac", "0.5"]):
            with self.subTest(extra=extra), self.assertRaisesRegex(
                    mapping.ServerArgsError, "effective_args_mismatch"):
                construct(self.spec_with(extra_args=extra), self.placement())

    # T52: native resolution cannot change the share before the first check.
    def test_declared_fixed_share_peak_refuses_native_fraction_mutation(self):
        memory = self.public["settings"]["memory"]
        peak = AVAILABLE // 2
        memory.update(request_bytes=peak, static_bytes=peak, margin_bytes=0,
                      declared_peak_bytes=peak,
                      share={"units": 7800000000, "total_bytes": AVAILABLE})

        class ChangedArgs(SyntheticArgs):
            def resolve_once(self):
                super().resolve_once()
                self.mem_fraction_static = 0.77

        with mock.patch("builtins.open", mock.mock_open(
                read_data=("MemTotal: %d kB\n" % (AVAILABLE // 1024)).encode())):
            with self.assertRaisesRegex(
                    mapping.ServerArgsError, "effective_args_mismatch"):
                construct(self.build(), self.placement(), ChangedArgs)

    # T52 / ADR 0014 A25: a frozen unified denominator must match this launch
    # in either direction. Only the host admission gate can prove a cgroup limit.
    def test_fixed_memory_share_refuses_changed_memory_total(self):
        for before, now in ((130663170048, 130662936576),
                            (130662936576, 130663170048)):
            for declared in (False, True):
                memory = self.public["settings"]["memory"]
                charge = ((before * 8 + 9) // 10 if not declared else before // 2)
                memory.update(request_bytes=charge, static_bytes=charge,
                              margin_bytes=0,
                              share={"units": 8000000000, "total_bytes": before})
                if declared:
                    memory["declared_peak_bytes"] = charge
                else:
                    memory.pop("declared_peak_bytes", None)
                with self.subTest(before=before, now=now, declared=declared), mock.patch(
                        "builtins.open", mock.mock_open(
                            read_data=("MemTotal: %d kB\n" % (now // 1024)).encode())):
                    with self.assertRaisesRegex(
                            mapping.ServerArgsError, "fixed_share_memory_total_changed"):
                        mapping.construct_server_args(
                            self.build(), self.placement(), synthetic_constructor, now // 2)

    # T52: fixed share needs physical total, never a fallback to MemAvailable.
    def test_fixed_memory_share_refuses_missing_or_invalid_host_total(self):
        memory = self.public["settings"]["memory"]
        ceiling = (AVAILABLE * 8 + 9) // 10
        memory.update(request_bytes=ceiling, static_bytes=ceiling, margin_bytes=0,
                      share={"units": 8000000000, "total_bytes": AVAILABLE})
        spec = self.build()
        for contents in (b"MemAvailable: 100 kB\n", b"MemTotal: 0 kB\n",
                         b"MemTotal: -1 kB\n", b"MemTotal: 100 MB\n",
                         b"MemTotal: invalid kB\n"):
            with self.subTest(contents=contents), mock.patch(
                    "builtins.open", mock.mock_open(read_data=contents)):
                with self.assertRaisesRegex(
                        mapping.ServerArgsError, "memory_grant_unavailable"):
                    mapping.construct_server_args(
                        spec, self.placement(), synthetic_constructor, AVAILABLE // 2)

    # T52 / ADR 0019: discrete shares retain their observed card-total basis.
    def test_fixed_memory_share_discrete_uses_card_total_not_host_memory(self):
        memory = self.public["settings"]["memory"]
        ceiling = (AVAILABLE * 8 + 9) // 10
        memory.update(request_bytes=ceiling, static_bytes=ceiling, margin_bytes=0,
                      device_total_bytes=AVAILABLE,
                      share={"units": 8000000000, "total_bytes": AVAILABLE})
        with mock.patch("builtins.open", side_effect=AssertionError("host memory read")):
            result = mapping.construct_server_args(
                self.build(), self.placement(), synthetic_constructor, AVAILABLE // 2)
        self.assertEqual(result._native.mem_fraction_static, 0.8)
        memory["device_total_bytes"] = AVAILABLE + 1
        with self.assertRaisesRegex(
                mapping.ServerArgsError, "fixed_share_total_exceeds_ceiling"):
            mapping.construct_server_args(
                self.build(), self.placement(), synthetic_constructor, AVAILABLE // 2)

    def build_without(self, key):
        self.public["settings"].pop(key, None)
        return self.build()

    def seen(self, spec):
        captured = {}

        def constructor(**kwargs):
            captured.update(kwargs)
            return synthetic_constructor(**kwargs)
        constructor.add_cli_args = SyntheticArgs.add_cli_args
        constructor.__struct_fields__ = SyntheticArgs.__struct_fields__
        construct(spec, self.placement(), constructor).revalidate()
        return captured

    # T14 T22: reserved settings are rendered by keystone from binding and grant.
    def test_reserved_subset_is_rendered_from_binding_placement_and_grant(self):
        kwargs = self.seen(self.build())
        expected = {
            "model_path": self.root, "tokenizer_path": self.root,
            "served_model_name": self.public["served_name"],
            "api_key": self.inference.decode(), "admin_api_key": self.admin.decode(),
            "host": "127.0.0.1", "port": 20001, "device": "cuda", "base_gpu_id": 1,
            "revision": None, "tp_size": 1, "dp_size": 1, "pp_size": 1, "ep_size": 1,
            "nnodes": 1, "node_rank": 0, "gpu_id_step": 1,
            "mem_fraction_static": 0.0625, "enable_memory_saver": True,
            "enable_weights_cpu_backup": False, "enable_draft_weights_cpu_backup": False,
            "cpu_offload_gb": 0, "disaggregation_mode": "null",
            "enable_hierarchical_cache": False, "enable_lmcache": False,
            "enable_flexkv": False, "grpc_port": None, "grpc_mode": False,
            "smg_grpc_mode": False, "sidecar": None, "use_ray": False,
            "skip_server_warmup": True, "log_requests": False,
            "enable_metrics": True, "enable_cache_report": True, "quantize_and_serve": False,
            "trust_remote_code": False, "tokenizer_worker_num": 1,
            "detokenizer_worker_num": 1,
            "disable_prefill_cuda_graph": True, "disable_decode_cuda_graph": True,
            "cuda_graph_backend_prefill": "disabled", "cuda_graph_backend_decode": "disabled",
        }
        for key, value in expected.items():
            with self.subTest(key=key):
                self.assertEqual(kwargs[key], value)
                self.assertIs(type(kwargs[key]), type(value))
        # ADR 0014 §9: nothing from the retired single-checkpoint pin remains.
        for retired in ("context_length", "max_running_requests", "max_total_tokens",
                        "dtype", "kv_cache_dtype", "quantization", "enable_multimodal",
                        "load_format", "language_only"):
            self.assertNotIn(retired, kwargs)

    # T14: typed fields pass as the engine spells them, for any model.
    def test_typed_fields_render_for_any_model(self):
        spec = self.spec_with(
            dtype="bfloat16", quantization="modelopt_fp4", kv_cache_dtype="fp8_e4m3",
            context_length=32768, max_running_requests=16, cuda_graphs=True,
            language_model_only=True, max_total_tokens=65536, chunked_prefill_size=4096,
            tokenizer_workers=2)
        kwargs = self.seen(spec)
        for key, value in (("dtype", "bfloat16"), ("quantization", "modelopt_fp4"),
                           ("kv_cache_dtype", "fp8_e4m3"), ("context_length", 32768),
                           ("max_running_requests", 16), ("language_model_only", True),
                           ("max_total_tokens", 65536), ("chunked_prefill_size", 4096),
                           ("tokenizer_worker_num", 2)):
            with self.subTest(key=key):
                self.assertEqual(kwargs[key], value)
        # cuda_graphs: true leaves the engine's own graph defaults in place.
        for graph in ("disable_prefill_cuda_graph", "disable_decode_cuda_graph",
                      "cuda_graph_backend_prefill", "cuda_graph_backend_decode"):
            self.assertNotIn(graph, kwargs)

    # T14 T22 / ADR 0014 §2 / SPEC §8.1 / #236: each disabled phase maps to
    # its 0.5.22 CLI-equivalent keyword; enabled phases retain native defaults.
    def test_cuda_graph_phases_render_independently(self):
        for prefill in (False, True):
            for decode in (False, True):
                policy = dict(prefill=prefill, decode=decode)
                with self.subTest(policy=policy):
                    kwargs = self.seen(self.spec_with(cuda_graphs=policy))
                    for phase, enabled in policy.items():
                        disable = "disable_" + phase + "_cuda_graph"
                        backend = "cuda_graph_backend_" + phase
                        if enabled:
                            self.assertNotIn(disable, kwargs)
                            self.assertNotIn(backend, kwargs)
                        else:
                            self.assertIs(kwargs[disable], True)
                            self.assertEqual(kwargs[backend], "disabled")

    # T14 T22 / SPEC §8.1: resolved drift checks apply only to disabled phases.
    def test_independent_disabled_phase_must_survive_resolution(self):
        for phase in ("prefill", "decode"):
            policy = dict(prefill=True, decode=True)
            policy[phase] = False
            def changed(**kwargs):
                effective = synthetic_constructor(**kwargs)
                effective.resolve_once()
                effective.resolve_once = lambda: None
                getattr(effective.cuda_graph_config, phase).backend = "full"
                return effective
            with self.subTest(phase=phase), self.assertRaises(mapping.ServerArgsError):
                construct(self.spec_with(cuda_graphs=policy), self.placement(), changed)

    def test_residency_decides_saver_and_weight_backup(self):
        kwargs = self.seen(self.spec_with(memory_saver=True, cpu_weight_backup=True,
                                          weight_restore="cpu_backup"))
        self.assertIs(kwargs["enable_weights_cpu_backup"], True)
        kwargs = self.seen(self.spec_with(memory_saver=False, cpu_weight_backup=False,
                                          weight_restore="disk_reload", cuda_graphs=None))
        self.assertIs(kwargs["enable_memory_saver"], False)

    # T14: ADR 0024. Parsers chosen at launch reach the constructor under
    # their field names; absent, nothing is passed and the engine has none.
    def test_chosen_parsers_reach_the_constructor(self):
        kwargs = self.seen(self.spec_with(tool_call_parser="qwen3_coder",
                                          reasoning_parser="qwen3"))
        self.assertEqual(kwargs["tool_call_parser"], "qwen3_coder")
        self.assertEqual(kwargs["reasoning_parser"], "qwen3")
        self.public["settings"].pop("tool_call_parser")
        self.public["settings"].pop("reasoning_parser")
        kwargs = self.seen(self.build())
        self.assertNotIn("tool_call_parser", kwargs)
        self.assertNotIn("reasoning_parser", kwargs)

    # T14: ADR 0024. A chosen parser and the same destination in the extras
    # never both reach the engine (resolution prevents it; this rechecks).
    def test_a_chosen_parser_and_the_same_extra_are_refused(self):
        constructor = mock.Mock(side_effect=AssertionError("constructed"))
        constructor.add_cli_args = SyntheticArgs.add_cli_args
        constructor.__struct_fields__ = SyntheticArgs.__struct_fields__
        with self.assertRaises(mapping.ServerArgsError) as caught:
            construct(self.spec_with(reasoning_parser="qwen3",
                                     extra_args=["--reasoning-parser", "qwen3"]),
                      self.placement(), constructor)
        self.assertEqual(caught.exception.code, "effective_args_mismatch")

    # T14: ADR 0014 amendment A14. The state slots sized at launch reach the
    # constructor; absent, nothing is passed and SGLang sizes its own pool.
    def test_sized_state_slots_reach_the_constructor(self):
        kwargs = self.seen(self.spec_with(max_mamba_cache_size=40))
        self.assertEqual(kwargs["max_mamba_cache_size"], 40)
        kwargs = self.seen(self.build_without("max_mamba_cache_size"))
        self.assertNotIn("max_mamba_cache_size", kwargs)

    # T14: ADR 0014 amendment A14. Sized slots and extras that size the same
    # pool never both reach the engine (resolution prevents it; this rechecks).
    def test_sized_state_slots_and_a_state_extra_are_refused(self):
        constructor = mock.Mock(side_effect=AssertionError("constructed"))
        constructor.add_cli_args = SyntheticArgs.add_cli_args
        constructor.__struct_fields__ = SyntheticArgs.__struct_fields__
        for extra in (["--max-mamba-cache-size", "64"], ["--mamba-full-memory-ratio", "0.5"]):
            with self.subTest(extra=extra):
                with self.assertRaises(mapping.ServerArgsError) as caught:
                    construct(self.spec_with(max_mamba_cache_size=40, extra_args=extra),
                              self.placement(), constructor)
                self.assertEqual(caught.exception.code, "effective_args_mismatch")

    # T21 / ADR 0033 §11: parser destinations own caches, not spelling or
    # approval. Optional linker destinations are not required record fields.
    def test_external_linker_is_reserved_without_requiring_new_fields(self):
        from runtime import extra_args_policy as policy
        approved = policy.parse_approvals(
            '{"options": ["--enable-unified-cache-external-linker",'
            '"--unified-cache-external-linker-backend",'
            '"--unified-cache-external-linker-config"], "paths": [],'
            '"trust_remote_code": false}')
        for layout in (SyntheticArgs, NewLayoutArgs):
            for extra in (["--enable-unified-cache-external-linker"],
                          ["--enable-unified-cache-ext"],
                          ["--unified-cache-external-linker-backend=dynamic"],
                          ["--unified-cache-external-linker-b=dynamic"],
                          ["--unified-cache-external-linker-config={}"],
                          ["--unified-cache-external-linker-c={}"]):
                with self.subTest(layout=layout.__name__, extra=extra):
                    with self.assertRaises(mapping.ServerArgsError) as caught:
                        mapping.construct_server_args(
                            self.spec_with(extra_args=extra), self.placement(),
                            layout, AVAILABLE, approvals=approved)
                    self.assertEqual(caught.exception.code, "effective_args_mismatch")
            self.public["settings"]["extra_args"] = []
            construct(self.build(), self.placement(), layout).revalidate()

    # T14 T22 / ADR 0017 §2: a removed extra is a closed parser refusal,
    # not a constructor failure, in both supported argument layouts.
    def test_removed_speculative_skip_argument_is_rejected_cleanly(self):
        for layout in (SyntheticArgs, NewLayoutArgs):
            with self.subTest(layout=layout.__name__), self.assertRaises(
                    mapping.ServerArgsError) as caught:
                construct(self.spec_with(extra_args=["--speculative-skip-dp-mlp-sync"]),
                          self.placement(), layout)
            self.assertEqual(caught.exception.code, "invalid_extra_args")

    # T47 T14 (ADR 0036 §2): keystone renders `is_embedding` only for an
    # embeddings deployment; no extra argument may set it on any API.
    def test_is_embedding_is_rendered_by_keystone_only(self):
        constructor = mock.Mock(side_effect=AssertionError("constructed"))
        constructor.add_cli_args = SyntheticArgs.add_cli_args
        constructor.__struct_fields__ = SyntheticArgs.__struct_fields__
        for embedding in (False, True):
            with self.subTest(embedding=embedding):
                settings = {"extra_args": ["--is-embedding"]}
                if embedding:
                    settings["is_embedding"] = True
                with self.assertRaises(mapping.ServerArgsError) as caught:
                    construct(self.spec_with(**settings), self.placement(), constructor)
                self.assertEqual(caught.exception.code, "effective_args_mismatch")
        self.public["settings"]["extra_args"] = []
        kwargs = self.seen(self.spec_with(is_embedding=True))
        self.assertIs(kwargs["is_embedding"], True)
        kwargs = self.seen(self.build_without("is_embedding"))
        self.assertNotIn("is_embedding", kwargs)
        # The descriptor carries the setting only as `true`.
        with self.assertRaises(entry.LaunchError) as caught:
            self.spec_with(is_embedding=False)
        self.assertEqual(caught.exception.code, "invalid_descriptor")

    # T43 T47 T22 / ADR 0030 §6, ADR 0036 §2: decision heads choose their
    # native prefill-only execution mode without changing the deployment API.
    def test_decision_head_may_resolve_to_embedding_mode(self):
        for layout in (SyntheticArgs, NewLayoutArgs):
            class DecisionHead(layout):
                def resolve_once(self):
                    super().resolve_once()
                    self.is_embedding = True
                    self.disable_radix_cache = True
                    self.chunked_prefill_size = -1

            with self.subTest(layout=layout.__name__):
                checked = construct(self.build(), self.placement(), DecisionHead)
                checked.revalidate()
                self.assertIs(checked._native.resolved_dict()["is_embedding"], True)

    # T47 T22: explicit embeddings still pin their mode in either layout.
    def test_an_embeddings_launch_cannot_resolve_out_of_embedding_mode(self):
        for layout in (SyntheticArgs, NewLayoutArgs):
            class NotEmbedding(layout):
                def resolve_once(self):
                    super().resolve_once()
                    self.is_embedding = False

            with self.subTest(layout=layout.__name__), self.assertRaises(
                    mapping.ServerArgsError) as caught:
                construct(self.spec_with(is_embedding=True), self.placement(), NotEmbedding)
            self.assertEqual(caught.exception.code, "effective_args_mismatch")

    # T14: ADR 0008 amendment 2026-10-08. A declared drafter's directory,
    # which keystone materialized, reaches the constructor as the draft model
    # path with no host approval; absent, nothing is passed.
    def test_a_declared_drafter_reaches_the_constructor(self):
        kwargs = self.seen(self.spec_with(draft_model_path="/srv/models/sources/http/d"))
        self.assertEqual(kwargs["speculative_draft_model_path"],
                         "/srv/models/sources/http/d")
        kwargs = self.seen(self.build_without("draft_model_path"))
        self.assertNotIn("speculative_draft_model_path", kwargs)

    # T14: ADR 0008 amendment 2026-10-08. A declared drafter and an approved
    # draft path among the extras never both reach the engine (resolution
    # prevents it; this rechecks).
    def test_a_declared_drafter_and_a_draft_path_extra_are_refused(self):
        from runtime import extra_args_policy as policy
        approved = policy.parse_approvals(
            '{"options": ["--speculative-draft-model-path"], "paths": ["/srv/drafters"],'
            ' "trust_remote_code": false}')
        extra = ["--speculative-draft-model-path", "/srv/drafters/d"]
        mapping.construct_server_args(self.spec_with(extra_args=extra), self.placement(),
                                      synthetic_constructor, AVAILABLE, approvals=approved)
        constructor = mock.Mock(side_effect=AssertionError("constructed"))
        constructor.add_cli_args = SyntheticArgs.add_cli_args
        constructor.__struct_fields__ = SyntheticArgs.__struct_fields__
        with self.assertRaises(mapping.ServerArgsError) as caught:
            mapping.construct_server_args(
                self.spec_with(draft_model_path="/srv/models/d", extra_args=extra),
                self.placement(), constructor, AVAILABLE, approvals=approved)
        self.assertEqual(caught.exception.code, "effective_args_mismatch")

    # T45 (ADR 0033 §4): a launch whose LMCache server is up turns the
    # connector on through the reserved subset, with its own file; without
    # one the constant pins keep it off, exactly as before.
    def test_an_lmcache_config_file_turns_the_connector_on_as_reserved_values(self):
        config = "/var/lib/keystone/lmcache/i/config.yaml"
        kwargs = self.seen(self.spec_with(lmcache_config_file=config))
        self.assertIs(kwargs["enable_lmcache"], True)
        self.assertEqual(kwargs["lmcache_config_file"], config)
        kwargs = self.seen(self.build_without("lmcache_config_file"))
        self.assertIs(kwargs["enable_lmcache"], False)
        self.assertIsNone(kwargs["lmcache_config_file"])

    # T45 T22 (ADR 0033 §4): the rendered connector is pinned after SGLang's
    # own resolution: turned off, turned on, or another file is a closed
    # mismatch.
    def test_resolution_changing_the_lmcache_connector_is_a_closed_mismatch(self):
        config = "/var/lib/keystone/lmcache/i/config.yaml"
        for with_file, key, replacement in (
                (True, "enable_lmcache", False),
                (True, "lmcache_config_file", "/tmp/elsewhere.yaml"),
                (True, "lmcache_config_file", None),
                (False, "enable_lmcache", True),
                (False, "lmcache_config_file", config)):
            def changed(**kwargs):
                effective = synthetic_constructor(**kwargs)
                effective.resolve_once()
                effective.resolve_once = lambda: None
                setattr(effective, key, replacement)
                return effective
            changed.add_cli_args = SyntheticArgs.add_cli_args
            spec = (self.spec_with(lmcache_config_file=config) if with_file
                    else self.build_without("lmcache_config_file"))
            with self.subTest(with_file=with_file, key=key), \
                    self.assertRaises(mapping.ServerArgsError) as caught:
                construct(spec, self.placement(), changed)
            self.assertEqual(caught.exception.code, "effective_args_mismatch")

    # T14: extra arguments flow in through the installed parser.
    def test_extra_arguments_reach_the_constructor_under_their_field_names(self):
        kwargs = self.seen(self.spec_with(extra_args=[
            "--reasoning-parser", "qwen3", "--schedule-policy=lpm",
            "--detokenizer-worker-num", "2", "--enable-flashinfer-allreduce-fusion"]))
        self.assertEqual(kwargs["reasoning_parser"], "qwen3")
        self.assertEqual(kwargs["schedule_policy"], "lpm")
        # ADR 0014 §4: a safe default the deployment may override.
        self.assertEqual(kwargs["detokenizer_worker_num"], 2)
        # Mirrors from_cli_args: a non-field parser destination is dropped.
        self.assertNotIn("enable_flashinfer_allreduce_fusion", kwargs)
        # Unset options keep the engine's defaults: nothing defaulted leaks in.
        self.assertNotIn("model_path_extra", kwargs)
        self.assertEqual(kwargs["host"], "127.0.0.1")

    # T21 / SPEC §9.1, ADR 0017 §2: no approval overrides listener ownership.
    def test_new_control_surface_extras_are_reserved_after_native_parsing(self):
        for extra in (["--attn-dp-size=2"], ["--attention-data-parallel-size", "2"],
                      ["--grpc-mode"], ["--grpc-port", "31000"],
                      ["--sidecar=fixture"], ["--sidecar-args=[]"],
                      ["--gated-launch-port=31000"], ["--enable-http-worker-reuseport"],
                      ["--weight-cache-mode=daemon"], ["--weight-cache-socket=/tmp/fixture.sock"]):
            with self.subTest(extra=extra), self.assertRaises(mapping.ServerArgsError) as caught:
                construct(self.spec_with(extra_args=extra), self.placement())
            self.assertEqual(caught.exception.code, "effective_args_mismatch")


    # T14 T21: reserved fields refused however spelled (abbreviation, alias,
    # `=value`, config file), before construction.
    def test_reserved_extra_arguments_are_refused_however_spelled(self):
        for extra in (["--port", "1"], ["--po", "1"], ["--port=1"],
                      ["--model", "/other"], ["--model-path", "/other"],
                      ["--tensor-parallel-size", "2"], ["--tp-size=2"],
                      ["--mem-fraction-static", "0.9"], ["--mem-frac", "0.9"],
                      ["--host", "0.0.0.0"], ["--ssl-keyfile", "/k"],
                      ["--config", "/tmp/c.yaml"], ["--conf", "/tmp/c.yaml"],
                      ["--enable-metrics"], ["--enable-cache-report"],
                      # Typed fields have one spelling: the typed field.
                      ["--dtype", "float16"], ["--context-length", "8"],
                      ["--disable-cuda-graph"]):
            with self.subTest(extra=extra):
                with self.assertRaises(mapping.ServerArgsError) as caught:
                    construct(self.spec_with(extra_args=extra), self.placement(),
                              lambda **kw: self.fail("constructor reached"))
                self.assertIn(caught.exception.code,
                              ("effective_args_mismatch", "invalid_extra_args"))

    # T21: SPEC §8.2 (owner decision 2026-10-20). Destinations that dump
    # requests, tensors or debug data, and the watermark key, are refused on
    # the destination the installed parser resolved, however spelled.
    def test_dump_destinations_are_refused_however_spelled(self):
        def unreachable(**_):
            self.fail("constructor reached")

        unreachable.add_cli_args = SyntheticArgs.add_cli_args
        unreachable.__struct_fields__ = SyntheticArgs.__struct_fields__
        for extra in (["--watermark-config", "/k.json"], ["--watermark-config={}"],
                      ["--watermark", "/k.json"],
                      ["--debug-tensor-dump-output-folder", "/tmp/d"],
                      ["--debug-tensor-dump-out=/tmp/d"],
                      ["--debug-tensor-dump-layers", "1"],
                      ["--msprobe-dump-config", "/c.json"], ["--msprobe", "/c.json"],
                      ["--export-metrics-to-file"],
                      ["--export-metrics-to-file-dir", "/tmp/m"],
                      ["--export-metrics-to-file-d=/tmp/m"],
                      ["--spec-trace-dir", "/tmp/t"], ["--spec-trace=/tmp/t"]):
            with self.subTest(extra=extra):
                with self.assertRaises(mapping.ServerArgsError) as caught:
                    construct(self.spec_with(extra_args=extra), self.placement(),
                              unreachable)
                self.assertEqual(caught.exception.code, "effective_args_mismatch")

    # T48 T21 (ADR 0037 §7, owner decision 2026-10-27 q7): the tracing
    # destinations are Keystone's, refused however spelled and whatever the
    # host approves, before construction.
    def test_tracing_destinations_are_refused_however_spelled(self):
        from runtime import extra_args_policy as policy

        def unreachable(**_):
            self.fail("constructor reached")

        unreachable.add_cli_args = SyntheticArgs.add_cli_args
        unreachable.__struct_fields__ = SyntheticArgs.__struct_fields__
        approved = policy.parse_approvals(
            '{"options": ["--enable-trace", "--otlp-traces-endpoint", '
            '"--otlp-service-name", "--trace-modules"], "paths": [], '
            '"trust_remote_code": false}')
        for extra in (["--enable-trace"], ["--enable-tr"],
                      ["--otlp-traces-endpoint", "http://collector:4317"],
                      ["--otlp-traces=http://collector:4317"],
                      ["--otlp-service-name", "mine"], ["--otlp-serv=mine"],
                      ["--trace-modules", "all"], ["--trace-mod=all"]):
            with self.subTest(extra=extra):
                with self.assertRaises(mapping.ServerArgsError) as caught:
                    mapping.construct_server_args(
                        self.spec_with(extra_args=extra), self.placement(), unreachable,
                        AVAILABLE, approved)
                self.assertEqual(caught.exception.code, "effective_args_mismatch")
                self.assertNotIn("collector", str(caught.exception))

    # T48 (ADR 0037 §7): a traced launch's descriptor names the endpoint, and
    # tracing is rendered and pinned as reserved values; without it nothing
    # is rendered. A resolution changing any pinned value is a mismatch.
    def test_a_trace_endpoint_turns_tracing_on_as_reserved_values(self):
        endpoint = "http://127.0.0.1:4318/v1/traces"
        kwargs = self.seen(self.spec_with(trace_endpoint=endpoint))
        self.assertIs(kwargs["enable_trace"], True)
        self.assertEqual(kwargs["otlp_traces_endpoint"], endpoint)
        self.assertEqual(kwargs["otlp_service_name"], "sglang")
        self.assertNotIn("trace_modules", kwargs)
        kwargs = self.seen(self.build_without("trace_endpoint"))
        for name in ("enable_trace", "otlp_traces_endpoint", "otlp_service_name"):
            self.assertNotIn(name, kwargs)
        for key, replacement in (("enable_trace", False),
                                 ("otlp_traces_endpoint", "http://elsewhere:4318"),
                                 ("otlp_service_name", "other")):
            def changed(**kwargs):
                effective = synthetic_constructor(**kwargs)
                effective.resolve_once()
                effective.resolve_once = lambda: None
                setattr(effective, key, replacement)
                return effective
            changed.add_cli_args = SyntheticArgs.add_cli_args
            with self.subTest(key=key), self.assertRaises(mapping.ServerArgsError) as caught:
                construct(self.spec_with(trace_endpoint=endpoint), self.placement(), changed)
            self.assertEqual(caught.exception.code, "effective_args_mismatch")

    # T21 T22: ADR 0014 §8, SPEC §8.2. A sensitive destination is refused on
    # what the installed parser resolved, so an abbreviation the deploy-time
    # spelling check could not know is still caught, before construction.
    def test_sensitive_destinations_need_host_approval_however_spelled(self):
        from runtime import extra_args_policy as policy
        for extra in (["--engine-info", "29500"], ["--engine-info-bootstrap-port=1"],
                      ["--decoupled-spec-bind", "tcp://0.0.0.0:1"],
                      ["--chat-template", "/tmp/chat.jinja"]):
            with self.subTest(extra=extra):
                constructor = mock.Mock(side_effect=AssertionError("constructed"))
                constructor.add_cli_args = SyntheticArgs.add_cli_args
                constructor.__struct_fields__ = SyntheticArgs.__struct_fields__
                with self.assertRaises(mapping.ServerArgsError) as caught:
                    mapping.construct_server_args(
                        self.spec_with(extra_args=extra), self.placement(),
                        constructor, AVAILABLE)
                self.assertEqual(caught.exception.code, "sensitive_option_refused")
        approved = policy.parse_approvals(
            '{"options": ["--engine-info-bootstrap-port"], "paths": [],'
            ' "trust_remote_code": false}')
        checked = mapping.construct_server_args(
            self.spec_with(extra_args=["--engine-info", "29500"]), self.placement(),
            synthetic_constructor, AVAILABLE, approvals=approved)
        self.assertEqual(checked._native.engine_info_bootstrap_port, 29500)
        # A chat template inside the checkpoint needs no approval.
        mapping.construct_server_args(
            self.spec_with(extra_args=["--chat-template", self.root + "/chat.jinja"]),
            self.placement(), synthetic_constructor, AVAILABLE)

    # T21: trust_remote_code runs checkpoint code; the host's approval is
    # rechecked at launch, not only at deploy time.
    def test_trust_remote_code_needs_host_approval_at_launch(self):
        from runtime import extra_args_policy as policy
        spec = self.spec_with(trust_remote_code=True)
        with self.assertRaises(mapping.ServerArgsError) as caught:
            mapping.construct_server_args(spec, self.placement(), synthetic_constructor,
                                          AVAILABLE)
        self.assertEqual(caught.exception.code, "sensitive_option_refused")
        approved = policy.parse_approvals(
            '{"options": [], "paths": [], "trust_remote_code": true}')
        mapping.construct_server_args(spec, self.placement(), synthetic_constructor,
                                      AVAILABLE, approvals=approved).revalidate()

    def test_malformed_or_unknown_extra_arguments_are_closed_failures(self):
        for extra in (["--no-such-option", "1"], ["--port"], ["positional"], ["--help"],
                      ["--context-length", "not-a-number"]):
            with self.subTest(extra=extra):
                constructor = mock.Mock(side_effect=AssertionError("constructed"))
                constructor.add_cli_args = SyntheticArgs.add_cli_args
                with self.assertRaises(mapping.ServerArgsError) as caught:
                    construct(self.spec_with(extra_args=extra), self.placement(), constructor)
                self.assertIn(caught.exception.code,
                              ("invalid_extra_args", "effective_args_mismatch"))
                self.assertNotIn("not-a-number", str(caught.exception))

    # T22: SGLang's own resolution runs, then only the reserved subset is rechecked.
    def test_resolution_changing_a_reserved_field_is_a_closed_mismatch(self):
        for key, replacement in (("port", 1), ("mem_fraction_static", 0.9),
                                 ("enable_metrics", False), ("host", "0.0.0.0"),
                                 ("enable_memory_saver", 1), ("tp_size", True),
                                 ("revision", "main"), ("trust_remote_code", True)):
            def changed(**kwargs):
                effective = synthetic_constructor(**kwargs)
                effective.resolve_once()
                effective.resolve_once = lambda: None
                setattr(effective, key, replacement)
                return effective
            changed.add_cli_args = SyntheticArgs.add_cli_args
            with self.subTest(key=key), self.assertRaises(mapping.ServerArgsError) as caught:
                construct(self.build(), self.placement(), changed)
            self.assertEqual(caught.exception.code, "effective_args_mismatch")

    def test_resolution_may_change_ordinary_fields(self):
        # ADR 0014 §6: only the reserved subset is revalidated; the engine's
        # resolution of ordinary and typed values is the engine's business.
        def changed(**kwargs):
            effective = synthetic_constructor(**kwargs)
            effective.resolve_once()
            effective.resolve_once = lambda: None
            effective.max_running_requests = 3
            effective.chunked_prefill_size = 2048
            return effective
        construct(self.spec_with(max_running_requests=16), self.placement(), changed)

    def test_missing_reserved_field_after_resolution_fails_closed(self):
        # ADR 0014 open issue 4: parser drift is visible, never silent.
        native = []

        def constructor(**kwargs):
            result = synthetic_constructor(**kwargs)
            native.append(result)
            return result
        checked = construct(self.build(), self.placement(), constructor)
        del native[0].enable_metrics
        with self.assertRaises(mapping.ServerArgsError):
            checked.revalidate()

    def test_disabled_graphs_must_survive_resolution(self):
        for phase in ("prefill", "decode"):
            def changed(**kwargs):
                effective = synthetic_constructor(**kwargs)
                effective.resolve_once()
                effective.resolve_once = lambda: None
                getattr(effective.cuda_graph_config, phase).backend = "full"
                return effective
            with self.subTest(phase=phase), self.assertRaises(mapping.ServerArgsError):
                construct(self.build(), self.placement(), changed)

    # T21 / SPEC §13.3: SGLang's own default level (info) unless the operator
    # opted into debug; request logging and crash dumps stay off either way,
    # so no prompt or completion text is logged (SGLang 0.5.21 logs request
    # text only under log_requests: srt/utils/request_logger.py:88-90, 159-163).
    def test_info_is_the_default_level_and_request_logging_stays_off(self):
        for selected, expected in ((None, "info"), ("0", "info"), ("true", "info"), ("1", "debug")):
            with self.subTest(selected=selected), mock.patch.dict(os.environ, {}, clear=True):
                if selected is not None:
                    os.environ["KEYSTONE_DEBUG_ENGINE_LOGS"] = selected
                result = construct(self.build(), self.placement())
                self.assertEqual(result._native.log_level, expected)
                self.assertEqual(result._native.log_level_http, expected)
                self.assertIs(result._native.log_requests, False)
                self.assertIsNone(result._native.log_requests_target)
                self.assertIsNone(result._native.crash_dump_folder)
                result.revalidate()

    def test_placement_must_match_binding_and_physical_namespace(self):
        for changes in ({"binding_id": "other"}, {"incarnation": "other"},
                        {"host_id": "other"}, {"hardware_fingerprint": "other"},
                        {"device_id": "other"}, {"memory_domain": "other"},
                        {"physical_gpu_uuid": "GPU-other"}, {"cuda_index": 0},
                        {"cuda_index": True}, {"cuda_index": -1}, {"cuda_index": 2},
                        {"cuda_visible_uuids": ("GPU-selected", "GPU-selected")},
                        {"cuda_visible_uuids": []}, {"physical_gpu_uuid": ""}):
            with self.subTest(changes=changes), self.assertRaises(mapping.ServerArgsError):
                construct(self.build(), self.placement(**changes),
                          lambda **kw: self.fail("constructor reached"))

    def test_revalidates_launchspec_even_if_directly_constructed(self):
        spec = self.build()
        for bad in (replace(spec, _public_json="{}"),
                    replace(spec, _checkpoint_root="/private/../other"),
                    replace(spec, _admin_key=spec._inference_key)):
            with self.assertRaises(mapping.ServerArgsError):
                construct(bad, self.placement(), lambda **kw: self.fail("constructor reached"))

    # T14: mem_fraction_static is rendered from the grant, never a pinned 0.75.
    def test_static_fraction_is_derived_from_the_grant_and_rounds_down(self):
        self.assertEqual(mapping.static_fraction(8 * GIB, 128 * GIB), 0.0625)
        self.assertEqual(mapping.static_fraction(40 * GIB, 119 * GIB), 0.3361)
        for static, available in ((0, GIB), (GIB, 0), (GIB, GIB), (2 * GIB, GIB),
                                  (1, 1 << 40), (True, GIB), (GIB, 1.0)):
            with self.subTest(static=static, available=available):
                with self.assertRaises(mapping.ServerArgsError) as caught:
                    mapping.static_fraction(static, available)
                self.assertEqual(caught.exception.code, "memory_grant_unavailable")

    def test_available_memory_reads_memavailable_only(self):
        with tempfile.NamedTemporaryFile("w") as meminfo:
            meminfo.write("MemTotal:       131072000 kB\nMemAvailable:   125000000 kB\n")
            meminfo.flush()
            self.assertEqual(mapping.available_memory_bytes(meminfo.name), 125000000 * 1024)
        with tempfile.NamedTemporaryFile("w") as meminfo:
            meminfo.write("MemTotal:       131072000 kB\n")
            meminfo.flush()
            with self.assertRaises(mapping.ServerArgsError):
                mapping.available_memory_bytes(meminfo.name)
        with self.assertRaises(mapping.ServerArgsError):
            mapping.available_memory_bytes("/nonexistent/meminfo")

    def test_grant_too_large_for_the_baseline_is_refused_before_construction(self):
        with self.assertRaises(mapping.ServerArgsError) as caught:
            mapping.construct_server_args(self.build(), self.placement(),
                                          lambda **kw: self.fail("constructed"), 4 * GIB)
        self.assertEqual(caught.exception.code, "memory_grant_unavailable")

    def test_resolution_failure_is_closed(self):
        def constructor(**kwargs):
            obj = synthetic_constructor(**kwargs)

            def fail():
                raise ValueError("private engine details")
            obj.resolve_once = fail
            return obj
        with self.assertRaises(mapping.ServerArgsError) as caught:
            construct(self.build(), self.placement(), constructor)
        self.assertEqual(str(caught.exception), "server_args_construction_failed")

    def test_constructor_errors_never_render_private_values(self):
        def broken(**kwargs):
            raise RuntimeError(str(kwargs))
        with self.assertRaises(mapping.ServerArgsError) as caught:
            construct(self.build(), self.placement(), broken)
        self.assertEqual(str(caught.exception), "server_args_construction_failed")
        for secret in (self.root, self.inference.decode(), self.admin.decode()):
            self.assertNotIn(secret, repr(caught.exception))

    # T16 (found live 2026-10-03): SGLang's own reason for refusing the
    # arguments (here language_model_only on an architecture it does not
    # support) reaches the private engine log, scrubbed of credentials, with
    # or without debug engine logs (SPEC §13.3: the default log is kept).
    def test_a_refusal_reason_is_logged_without_credentials(self):
        import contextlib
        import io
        key = self.inference.decode()

        def refusing(**kwargs):
            raise ValueError("--language-model-only does not support "
                             "['Qwen3_5ForConditionalGeneration'] " + key)
        for debug in ("1", None):
            with self.subTest(debug=debug):
                env = {} if debug is None else {"KEYSTONE_DEBUG_ENGINE_LOGS": debug}
                captured = io.StringIO()
                with mock.patch.dict(os.environ, env, clear=False), \
                        contextlib.redirect_stderr(captured):
                    if debug is None:
                        os.environ.pop("KEYSTONE_DEBUG_ENGINE_LOGS", None)
                    with self.assertRaises(mapping.ServerArgsError) as caught:
                        construct(self.build(), self.placement(), refusing)
                self.assertEqual(str(caught.exception), "server_args_construction_failed")
                text = captured.getvalue()
                self.assertIn("language-model-only does not support", text)
                self.assertNotIn(key, text)

    def test_import_is_cpu_only_and_the_boundary_requires_a_held_contract(self):
        original = __import__

        def guard(name, *args, **kwargs):
            if name.split(".")[0] in ("sglang", "torch", "torch_memory_saver"):
                self.fail("native import")
            return original(name, *args, **kwargs)
        with mock.patch("builtins.__import__", side_effect=guard):
            importlib.reload(mapping)
        # The guarded import seam is the only native import location, and the
        # audited argument mapper is never reached without a held contract.
        with mock.patch.object(entry, "_guarded_engine_import", side_effect=lambda: (object(), object())), \
                mock.patch.object(entry, "_require_capabilities"), \
                mock.patch.object(mapping, "construct_server_args",
                                  side_effect=AssertionError("constructed")):
            with self.assertRaises((AttributeError, TypeError)):
                entry._import_and_launch(self.build(), object())

    def test_closed_parser_never_exits_or_prints(self):
        parser = mapping._ClosedParser(add_help=False)
        parser.add_argument("--x", type=int)
        with self.assertRaises(mapping.ServerArgsError):
            parser.parse_args(["--x", "y"])
        self.assertIsInstance(parser, argparse.ArgumentParser)



class DiscreteBaselineTest(unittest.TestCase):
    # T26 / ADR 0014 open issue 2: on a discrete device the fraction is of the card.
    def test_device_total_is_the_baseline(self):
        memory = {"device_total_bytes": 16376 * 2**20}
        self.assertEqual(mapping.available_bytes_for(memory), 16376 * 2**20)
        self.assertEqual(mapping.static_fraction(8 * 2**30, 16 * 2**30), 0.5)

    # ADR 0014, note on amendment A14 (found live 2026-10-04): a discrete launch
    # whose pools keystone fixed renders its fraction from the static pool and
    # the baseline allowance, never the whole card; without one, the static pool.
    def test_the_allowance_raises_the_fraction_below_the_card(self):
        total = 16 * 2**30
        memory = {"static_bytes": 8 * 2**30, "device_total_bytes": total}
        self.assertEqual(mapping.fraction_bytes(memory, total), 8 * 2**30)
        memory["static_allowance_bytes"] = 2**30
        self.assertEqual(mapping.fraction_bytes(memory, total), 9 * 2**30)
        self.assertEqual(mapping.static_fraction(mapping.fraction_bytes(memory, total), total),
                         0.5625)
        memory["static_bytes"] = total - 2**20
        self.assertEqual(mapping.static_fraction(mapping.fraction_bytes(memory, total), total),
                         0.9999)
        for bad in (0, -1, True, 1.0):
            with self.subTest(bad=bad):
                with self.assertRaises(mapping.ServerArgsError):
                    mapping.fraction_bytes(dict(memory, static_allowance_bytes=bad), total)

    def test_unified_keeps_memavailable(self):
        with mock.patch.object(mapping, "available_memory_bytes", return_value=100):
            self.assertEqual(mapping.available_bytes_for({}), 100)

    def test_bad_device_total_is_refused(self):
        for bad in (0, -1, "16", 2**63, True, 16.0):
            with self.subTest(bad=bad):
                with self.assertRaises(mapping.ServerArgsError):
                    mapping.available_bytes_for({"device_total_bytes": bad})


class GroupModeTests(LaunchFixture, unittest.TestCase):
    placement = MappingTests.placement

    def kwargs(self, public, constructor=synthetic_constructor):
        captured = {}

        def recording(**kwargs):
            captured.update(kwargs)
            return constructor(**kwargs)
        recording.add_cli_args = SyntheticArgs.add_cli_args
        recording.__struct_fields__ = SyntheticArgs.__struct_fields__
        self.public = public
        construct(self.build_member(public), self.placement(), recording).revalidate()
        return captured

    # T22: group mode takes the five reserved fields from the descriptor; drift is refused.
    def test_group_fields_come_from_descriptor(self):
        args = self.kwargs(group_public(1, "eth9"))
        self.assertEqual((args["tp_size"], args["pp_size"], args["nnodes"], args["node_rank"],
                          args["dist_init_addr"]), (2, 1, 2, 1, "192.0.2.10:25000"))
        # ADR 0012: the worker's health server stays on its loopback port and
        # holds no key; ADR 0028 §12 (R12): the saver is on for every rank.
        self.assertEqual((args["host"], args["port"]), ("127.0.0.1", 8101))
        self.assertIsNone(args["api_key"])
        self.assertIsNone(args["admin_api_key"])
        self.assertIs(args["enable_memory_saver"], True)
        head = self.kwargs(group_public(0))
        self.assertEqual((head["tp_size"], head["nnodes"], head["node_rank"]), (2, 2, 0))
        self.assertEqual(head["api_key"], self.inference.decode())
        self.assertEqual(head["admin_api_key"], self.admin.decode())
        self.assertIs(head["enable_memory_saver"], True)
        for field, replacement in (("node_rank", 0), ("tp_size", 1), ("pp_size", 2),
                                   ("nnodes", 1), ("dist_init_addr", None),
                                   ("node_rank", True)):
            def drifted(**kwargs):
                effective = synthetic_constructor(**kwargs)
                effective.resolve_once()
                effective.resolve_once = lambda: None
                setattr(effective, field, replacement)
                return effective
            drifted.add_cli_args = SyntheticArgs.add_cli_args
            with self.subTest(field=field, replacement=replacement), \
                    self.assertRaises(mapping.ServerArgsError) as ctx:
                self.kwargs(group_public(1), drifted)
            self.assertEqual(ctx.exception.code, "group_drift:" + field)

    # T22: a group field missing from the resolved record is drift, never silent.
    def test_missing_group_field_is_drift(self):
        native = []

        def constructor(**kwargs):
            result = synthetic_constructor(**kwargs)
            native.append(result)
            return result
        self.public = group_public(1)
        checked = construct(self.build_member(self.public), self.placement(), constructor)
        del native[0].dist_init_addr
        with self.assertRaises(mapping.ServerArgsError) as ctx:
            checked.revalidate()
        self.assertEqual(ctx.exception.code, "group_drift:dist_init_addr")

    # T39: without a group the single-rank constants hold.
    def test_single_rank_constants_hold(self):
        captured = {}

        def recording(**kwargs):
            captured.update(kwargs)
            return synthetic_constructor(**kwargs)
        recording.add_cli_args = SyntheticArgs.add_cli_args
        construct(self.build(), self.placement(), recording).revalidate()
        self.assertEqual((captured["tp_size"], captured["nnodes"], captured["node_rank"],
                          captured["pp_size"], captured["dist_init_addr"]), (1, 1, 0, 1, None))
        self.assertEqual(captured["api_key"], self.inference.decode())


def tp_public(count=2):
    """ADR 0035 §4: a launch on `count` GPUs of one host, rank r on gpu<r>."""
    public = public_settings()
    public["devices"] = [dict(public["device"], device_id="gpu%d" % rank)
                         for rank in range(count)]
    return public


class LocalTensorParallelTests(LaunchFixture, unittest.TestCase):
    UUIDS = ("GPU-selected", "GPU-second")

    def setUp(self):
        super().setUp()
        self.public = tp_public()

    def placement(self, **changes):
        observation = mapping.ObservedPlacement(
            binding_id=self.public["binding_id"], incarnation=self.public["incarnation"],
            host_id="host-a", hardware_fingerprint="hardware-v1",
            device_id="gpu0", memory_domain="uma", physical_gpu_uuid="GPU-selected",
            cuda_visible_uuids=self.UUIDS, cuda_index=0, device_ids=("gpu0", "gpu1"))
        return replace(observation, **changes)

    def kwargs(self, constructor=synthetic_constructor):
        captured = {}

        def recording(**kwargs):
            captured.update(kwargs)
            return constructor(**kwargs)
        recording.add_cli_args = SyntheticArgs.add_cli_args
        recording.__struct_fields__ = SyntheticArgs.__struct_fields__
        construct(self.build(), self.placement(), recording).revalidate()
        return captured

    # T46 (ADR 0035 §4): tp_size is the descriptor's GPU count, rank r on the
    # r-th visible GPU (base 0, step 1); data, pipeline and expert parallel
    # and DP attention keep their single-host constants.
    def test_tp_size_and_base_come_from_the_device_list(self):
        args = self.kwargs()
        self.assertEqual(
            {field: args[field] for field in mapping.TP_FIELDS if field in args},
            {"tp_size": 2, "base_gpu_id": 0, "gpu_id_step": 1, "dp_size": 1, "pp_size": 1,
             "ep_size": 1, "enable_dp_attention": False, "nnodes": 1})
        self.public = tp_public(4)
        self.UUIDS = ("GPU-selected", "GPU-b", "GPU-c", "GPU-d")
        captured = {}

        def recording(**kwargs):
            captured.update(kwargs)
            return synthetic_constructor(**kwargs)
        recording.add_cli_args = SyntheticArgs.add_cli_args
        construct(self.build(), self.placement(device_ids=("gpu0", "gpu1", "gpu2", "gpu3")),
                  recording).revalidate()
        self.assertEqual(captured["tp_size"], 4)

    # T46: any tensor-parallel field SGLang's resolution changes is refused by name.
    def test_tp_drift_is_refused_by_field(self):
        for field, replacement in (("tp_size", 1), ("tp_size", 4), ("base_gpu_id", 1),
                                   ("gpu_id_step", 2), ("dp_size", 2), ("pp_size", 2),
                                   ("ep_size", 2), ("enable_dp_attention", True),
                                   ("nnodes", 2)):
            def drifted(**kwargs):
                effective = synthetic_constructor(**kwargs)
                effective.resolve_once()
                effective.resolve_once = lambda: None
                setattr(effective, field, replacement)
                return effective
            drifted.add_cli_args = SyntheticArgs.add_cli_args
            with self.subTest(field=field, replacement=replacement), \
                    self.assertRaises(mapping.ServerArgsError) as ctx:
                self.kwargs(drifted)
            self.assertEqual(ctx.exception.code, "tp_drift:" + field)

    # T46 T22 / ADR 0017 §2: the renamed attention width keeps its TP drift check.
    def test_new_layout_attention_width_is_pinned_and_rechecked(self):
        class NewArgs(SyntheticArgs):
            __struct_fields__ = tuple(
                name for name in SyntheticArgs.__struct_fields__
                if name not in ("enable_dp_attention", "smg_grpc_mode",
                                "smg_http_sidecar_port")) + ("attn_dp_size",)

        checked = construct(self.build(), self.placement(), NewArgs)
        self.assertEqual(checked._native.attn_dp_size, 1)
        self.assertFalse(hasattr(checked._native, "enable_dp_attention"))
        checked._native.attn_dp_size = 2
        with self.assertRaises(mapping.ServerArgsError) as caught:
            checked.revalidate()
        self.assertEqual(caught.exception.code, "tp_drift:attn_dp_size")

    # T21 T22 / ADR 0018 amendment A7: SGLang 1.0.0 adds allow_local_media_files
    # (default True) and kda_dwdp_size; both are pinned off when declared,
    # refused as extra arguments, and caught if resolution changes them.
    def test_sglang_100_local_media_and_kda_dwdp_are_pinned_and_refused(self):
        class Sglang100Args(SyntheticArgs):
            __struct_fields__ = tuple(
                name for name in SyntheticArgs.__struct_fields__
                if name not in ("enable_dp_attention", "smg_grpc_mode",
                                "smg_http_sidecar_port")
            ) + ("attn_dp_size", "allow_local_media_files", "kda_dwdp_size")

            @classmethod
            def add_cli_args(cls, parser):
                super().add_cli_args(parser)
                parser.add_argument("--allow-local-media-files",
                                    action=argparse.BooleanOptionalAction)
                parser.add_argument("--kda-dwdp-size", type=int)

        checked = construct(self.build(), self.placement(), Sglang100Args)
        self.assertIs(checked._native.allow_local_media_files, False)
        self.assertIsNone(checked._native.kda_dwdp_size)
        for extras in (["--allow-local-media-files"],
                       ["--no-allow-local-media-files"],
                       ["--kda-dwdp-size", "2"]):
            public = tp_public()
            public["settings"]["extra_args"] = extras
            spec = self.build(self.argv(public), self.payloads(public))
            with self.subTest(extras=extras), \
                    self.assertRaises(mapping.ServerArgsError) as caught:
                construct(spec, self.placement(), Sglang100Args)
            self.assertEqual(caught.exception.code, "effective_args_mismatch")
        checked._native.allow_local_media_files = True
        with self.assertRaises(mapping.ServerArgsError) as caught:
            checked.revalidate()
        self.assertEqual(caught.exception.code, "effective_args_mismatch")


    # T46 T22 (ADR 0035 §4): the observed namespace must list the plan's GPUs
    # in rank order from index 0.
    def test_device_list_drift_is_refused(self):
        for changes in ({"device_ids": ("gpu1", "gpu0")}, {"device_ids": ("gpu0",)},
                        {"device_ids": ()},
                        {"cuda_visible_uuids": ("GPU-other", "GPU-selected"), "cuda_index": 1},
                        {"cuda_visible_uuids": ("GPU-selected", "GPU-second", "GPU-third")}):
            with self.subTest(changes=changes), self.assertRaises(mapping.ServerArgsError) as ctx:
                construct(self.build(), self.placement(**changes),
                          lambda **kw: self.fail("constructor reached"))
            self.assertEqual(ctx.exception.code, "tp_drift:devices")
        # One GPU with a device list observed is no placement of it.
        self.public = public_settings()
        with self.assertRaises(mapping.ServerArgsError) as ctx:
            construct(self.build(), MappingTests.placement(self, device_ids=("gpu0", "gpu1")),
                      lambda **kw: self.fail("constructor reached"))
        self.assertEqual(ctx.exception.code, "placement_mismatch")

    # T46 (ADR 0035 §§4, 12): the descriptor's list is 2 to 64 distinct GPUs of
    # one host, rank 0 its device, never beside a group.
    def test_malformed_device_lists_are_refused(self):
        device = self.public["device"]
        for devices in ([device], [dict(device, device_id="gpu1"), device],
                        [device, device], [device, dict(device, host_id="host-b",
                                                        device_id="gpu1")],
                        [device, dict(device, device_id="gpu 1")], "gpu0,gpu1",
                        [dict(device, device_id="gpu%d" % n) for n in range(65)]):
            public = tp_public()
            public["devices"] = devices
            with self.subTest(devices=devices), self.assertRaises(entry.LaunchError):
                self.build(self.argv(public), self.payloads(public))
        public = group_public(0)
        public["devices"] = tp_public()["devices"]
        with self.assertRaises(entry.LaunchError):
            self.build(self.argv(public), self.payloads(public))


if __name__ == "__main__":
    unittest.main()
