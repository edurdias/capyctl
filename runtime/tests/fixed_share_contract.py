"""T52 CPU bridge: validate Rust-produced launches, never synthesize a launch.

The only engine stand-in is the existing vLLM argparse fixture. All descriptor
and effective-argument checks below are the production protected entrypoints.
"""

import argparse
import copy
import json
from pathlib import Path
import sys
from unittest import mock

# -I -S ignores environment/site hooks; the Rust caller supplies the source root.
sys.path.insert(0, str(Path(sys.argv[1]).resolve()))

from runtime import sglang_entry, vllm_entry  # noqa: E402
from runtime.tests.test_vllm_entry import fake_parser  # noqa: E402


def contract_vllm_parser():
    parser = fake_parser()
    # Production plans also render the router's typed concurrency bound. The
    # shared CPU fixture predates that ordinary option; retain all its reserved
    # parser actions and add only this scalar engine argument.
    serve = next(action.choices["serve"] for action in parser._actions
                 if isinstance(action, argparse._SubParsersAction))
    serve.add_argument("--max-num-seqs", type=int, default=256)
    return parser


def sglang_parts(case):
    argv = case["argv"][3:]
    public_index = argv.index("--public-settings-json") + 1
    launch_fd = argv[argv.index("--launch-descriptor-fd") + 1]
    public = json.loads(argv[public_index])
    private = json.loads(case["descriptors"][launch_fd])
    return argv, public_index, launch_fd, public, private


def check_sglang(case):
    argv = case["argv"][3:]
    spec = sglang_entry.build_launch(
        argv, lambda fd: case["descriptors"][str(fd)].encode("ascii")
    )
    public = json.loads(argv[argv.index("--public-settings-json") + 1])
    assert json.loads(spec._public_json) == public
    return spec


def refused(action, error_type, code):
    try:
        action()
    except error_type as error:
        assert error.code == code, (error.code, code)
    else:
        raise AssertionError("protected boundary accepted an inconsistent launch")


def sglang_refusals(case):
    count = 0

    def reject(change, sync_private=True):
        nonlocal count
        altered = copy.deepcopy(case)
        argv, index, fd, public, private = sglang_parts(altered)
        change(public["settings"]["memory"])
        if sync_private:
            private["public_settings"] = copy.deepcopy(public)
        argv[index] = json.dumps(public)
        altered["argv"] = altered["argv"][:3] + argv
        altered["descriptors"][fd] = json.dumps(private)
        refused(lambda: check_sglang(altered), sglang_entry.LaunchError,
                "invalid_descriptor")
        count += 1

    for peak in (None, False, True, 0, -1, 1.5, "95563022336", 2**63,
                 case["peak"] + 1):
        reject(lambda memory, peak=peak: memory.update(declared_peak_bytes=peak))
    reject(lambda memory: memory.pop("share"))
    reject(lambda memory: memory.pop("declared_peak_bytes"))
    reject(lambda memory: memory.update(margin_bytes=1,
                                       static_bytes=memory["request_bytes"] - 1))

    def above_total(memory):
        peak = memory["share"]["total_bytes"] + 1
        memory.update(request_bytes=peak, static_bytes=peak, declared_peak_bytes=peak)

    reject(above_total)
    for units in (True, False, 99_999_999, 9_900_000_001, 7_812_345_678.0,
                  "7812345678"):
        reject(lambda memory, units=units: memory["share"].update(units=units))
    for total in (True, False, 0, -1, 1.5, "137438953472", 2**62):
        reject(lambda memory, total=total: memory["share"].update(total_bytes=total))
    reject(lambda memory: memory["share"].update(unexpected=1))
    reject(lambda memory: memory.update(unexpected=1))
    # Both descriptors are individually valid here; their public settings differ.
    reject(lambda memory: memory["share"].update(units=7_812_345_679),
           sync_private=False)
    return count


def vllm_refusals(case):
    count = 0
    argv = case["argv"][3:]
    for raw in (["--gpu-memory-utilization", "0.2"],
                ["--gpu-memory-utilization=0.2"],
                ["--gpu-memory", "0.2"]):
        for marker in ([], [vllm_entry.EXTRA_MARKER]):
            refused(lambda: vllm_entry.resolve(argv + marker + raw, contract_vllm_parser()),
                    vllm_entry.LaunchError, "effective_args_mismatch")
            count += 1
    # Exercise resolve's post-parser check, not an independent comparison. The
    # CPU parser fixture changes the full/typed parse but not the reserved parse.
    parser = contract_vllm_parser()
    parse = parser.parse_args

    def drift(tokens):
        namespace = parse(tokens)
        if "--max-model-len" in tokens:
            namespace.gpu_memory_utilization = 0.2
        return namespace

    with mock.patch.object(parser, "parse_args", side_effect=drift):
        refused(lambda: vllm_entry.resolve(argv, parser), vllm_entry.LaunchError,
                "effective_args_mismatch")
    return count + 1


def main():
    cases = json.load(sys.stdin)
    rejected = 0
    sglang_negative = False
    vllm_negative = False
    for case in cases:
        try:
            if case["engine"] == "sglang":
                check_sglang(case)
                _, _, _, public, _ = sglang_parts(case)
                memory = public["settings"]["memory"]
                if "share" in memory:
                    assert memory["share"]["units"] == 7_812_345_678
                if (not sglang_negative and "declared_peak_bytes" in memory
                        and memory["request_bytes"] * 10_000_000_000
                        < memory["share"]["total_bytes"] * memory["share"]["units"]):
                    case["peak"] = memory["declared_peak_bytes"]
                    rejected += sglang_refusals(case)
                    sglang_negative = True
            else:
                namespace = vllm_entry.resolve(case["argv"][3:], contract_vllm_parser())
                assert namespace.gpu_memory_utilization == 0.7812345678
                assert namespace.kv_cache_memory_bytes is None
                assert namespace.max_model_len == 4096
                if not vllm_negative:
                    rejected += vllm_refusals(case)
                    vllm_negative = True
        except BaseException as error:
            raise AssertionError(case["name"]) from error
    assert sglang_negative and vllm_negative
    assert "sglang" not in sys.modules and "vllm" not in sys.modules
    print(json.dumps({"accepted": len(cases), "rejected": rejected}))


if __name__ == "__main__":
    main()
