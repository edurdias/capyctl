"""P4 contracts that can be established without fault-injection/collector helpers."""
import base64
import json
import math
import re
import struct

from .engines import document, passing_canary, stopped


SKIPS = {
    "TR1": "Needs wheel provenance, non-executing detection audit, CUDA/OpenMPI companion evidence and no-CUDA-context registration observation.",
    "TR2": "Needs direct version/readiness step evidence, rendered YAML and both tool-call/reasoning parser assertions; P3 chat is not equivalent.",
    "TR4": "Needs the single load-reader's burst/lull observations, not direct metrics polling that starts another reader.",
    "TR5": "Needs client-cut injection, engine abort timing, uncertain leases and 32-cut single-restart proof.",
    "TR6": "Needs per-process memory disappearance, five fresh-launch cycles and exact deep refusal code, beyond P3 verified stop.",
    "TR7": "Needs complete pre-launch refusal matrix including reserved LLM API nested keys and exact refusal codes.",
    "TR8": "Needs cold-start outbound sockets sampled each second and sanitized telemetry/offline environment-name assertions.",
    "TR9": "Needs owned-process SIGKILL, process-group/listener proof and release-order evidence.",
    "TR10": "Needs authorized unmanaged MPI baseline with process/session/listener inventory; managed throughput alone is insufficient.",
    "TR11": "Needs enrolled host ingress and TR5's cancellation settlement protocol.",
}
SKIPS = {key: "not implemented: " + reason for key, reason in SKIPS.items()}
ROWS = [dict(id=key, priority=4, budget=1, criteria=reason) for key, reason in SKIPS.items()]
ROWS += [dict(id=key, priority=4, budget=1200, criteria=criteria) for key, criteria in (
    ("EM2", "Full embedding input/encoding/dimension/error contract on vLLM, SGLang and llama.cpp."),
    ("EM4", "Restart each embeddings deployment and require a journaled passing reference canary."))]
ROWS += [dict(id=key, priority=4, budget=budget, criteria=criteria) for key,budget,criteria in (
    ("TF1",120,"Exact TensorFold 1.0.0 and current 1.3.7 registration, archive checksums and native capabilities beside 0.6.6, with explicit name collision refusal."),
    ("TF11",120,"Exact TensorFold 1.1.5 registration beside 1.0.0 and 0.6.6, archive checksums and native capabilities."),
    ("OT11",300,"Non-loopback engine tracing and reserved profile argument/environment refusals."))]
EMBEDDING_ENGINES = ("vllm034", "sglang0523", "llamacpp110")


def vectors(ctx, response, name, count):
    ctx.assertion(response.get("status") == 200, "embedding request failed")
    body = document(response)
    ctx.assertion(body.get("model") == name, "embedding public model name not preserved")
    data = body.get("data", [])
    ctx.assertion(len(data) == count, "embedding count mismatch")
    ctx.assertion([item.get("index") for item in data] == list(range(count)), "embedding order/index mismatch")
    return [item["embedding"] for item in data]


def embedding(ctx, name, inputs, **fields):
    body = {"model": name, "input": inputs, **fields}
    response = ctx.request(name, path="/v1/embeddings", body=body)
    ctx.index += 1
    ctx.save("embedding-response-" + str(ctx.index), dict(path="/v1/embeddings", request=body, response=response))
    return response


def contract(ctx, name, engine):
    records = []
    for inputs, count in (("qualification probe", 1), (["first", "second"], 2), ([100, 101], 1), ([[100, 101], [102, 103]], 2)):
        result = embedding(ctx, name, inputs)
        values = vectors(ctx, result, name, count)
        ctx.assertion(all(isinstance(v, list) and v and all(isinstance(x, (float, int)) and math.isfinite(x) for x in v) for v in values), "invalid float vector")
        records.append({"count": count, "dimensions": [len(v) for v in values]})
    plain_response = embedding(ctx, name, "qualification probe", encoding_format="float")
    reference = vectors(ctx, plain_response, name, 1)[0]
    encoded = vectors(ctx, embedding(ctx, name, "qualification probe", encoding_format="base64"), name, 1)[0]
    raw = base64.b64decode(encoded, validate=True)
    ctx.assertion(len(raw) == 4 * len(reference), "base64 byte length mismatch")
    decoded = struct.unpack("<" + "f" * len(reference), raw)
    ctx.assertion(all(math.isclose(a, b, rel_tol=1e-6, abs_tol=1e-7) for a, b in zip(reference, decoded)), "base64 differs beyond float32 rounding")
    reduced = embedding(ctx, name, "qualification probe", dimensions=256)
    if engine.startswith("llama"):
        ctx.assertion(reduced.get("status") == 400 and "invalid_request" in json.dumps(reduced.get("body")),
                      "llama.cpp did not refuse non-native dimensions with invalid_request")
    else:
        ctx.assertion(len(vectors(ctx, reduced, name, 1)[0]) == 256, "dimension reduction not applied")
    for inputs, fields in (("probe", {"stream": True}), ("probe", {"unknown_field": 1}), ("", {})):
        result = embedding(ctx, name, inputs, **fields)
        ctx.assertion(result.get("status") == 400 and "invalid_request" in json.dumps(result.get("body")), "invalid input not refused by CapyCTL")
    result = embedding(ctx, name, [100] * 32769)
    ctx.assertion(result.get("status", 200) >= 400 and "engine_rejected" in json.dumps(result.get("body")), "overlength input missing engine_rejected")
    body = plain_response.get("body")
    keys = list(json.loads(body) if isinstance(body, str) else body)
    ctx.assertion("model" in keys and "data" in keys, "response field ordering unavailable")
    records.append({"model_before_data": keys.index("model") < keys.index("data"), "base64_max_abs_error": max(abs(a-b) for a,b in zip(reference, decoded))})
    return records

def restart_canary_verdict(events):
    # ADR 0036 EM4 explicitly requires a verdict event after stop/start.
    for event in events:
        text = json.dumps(event).lower().replace("_", " ")
        if ("canary" in text and re.search(r"\b(pass|passed|success|succeeded|matched)\b", text)
                and not re.search(r"\b(fail|failed|mismatch)\b", text)):
            return True
    return False



def run(ctx, row):
    if row["id"].startswith("TR"):
        return dict(verdict="skip", reason="TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11)", evidence={})
    if row["id"] in SKIPS:
        return dict(verdict="skip", reason=SKIPS[row["id"]], evidence={})
    evidence = {}
    try:
        if row["id"] in ("TF1", "TF11"):
            return native_registration(ctx, row, evidence)
        if row["id"] == "OT11":
            return tracing_refusals(ctx, evidence)
        for engine in EMBEDDING_ENGINES:
            name = row["id"].lower() + "-" + engine
            extra = {}
            if row["id"] == "EM2" and engine.startswith(("vllm", "sglang")):
                # ADR 0036 §2: ordinary HF overrides enroll this Matryoshka model.
                flag = "--hf-overrides" if engine.startswith("vllm") else "--json-model-override-args"
                extra = {"engine_config": {"accept_extra_args": True,
                         "extra_args": [flag, '{"is_matryoshka":true}']}}
            ctx.deploy(name, engine, model="embedding", api="embeddings",
                       residency="restart_only", extra=extra)
            if extra:
                ctx.save(name + "-launch", dict(override=extra, settings=ctx.engine_args(name)))
            if row["id"] == "EM2":
                evidence[engine] = contract(ctx, name, engine)
            else:
                vectors(ctx, embedding(ctx, name, "qualification probe"), name, 1)
                before_events = len(ctx.events())
                stopped(ctx, name)
                ctx.lifecycle("start", name)
                vectors(ctx, embedding(ctx, name, "qualification probe"), name, 1)
                events = ctx.events()[before_events:]
                evidence[engine] = {"events": events, "canary": passing_canary(ctx, name, restore=False)}
                ctx.save(name + "-restart-evidence", evidence[engine])
                ctx.assertion(restart_canary_verdict(events), "restart missing passing reference-canary verdict event (ADR0036 EM4)")
            ctx.save(name + "-contract", evidence[engine])
            stopped(ctx, name)
        return dict(verdict="pass", reason="All three engine contracts passed", evidence=evidence)
    except (AssertionError, ValueError, TypeError, KeyError, struct.error) as error:
        return dict(verdict="fail", reason=str(error), evidence=evidence)




def native_registration(ctx,row,evidence):
    import hashlib
    from pathlib import Path
    # T41 / ADR0039: the stable target never substitutes for exact older rows.
    legacy="tensorfold"
    if ("standalone",legacy) not in ctx.registered:
        ctx.cli("engine","add",ctx.installation("TENSORFOLD_066"),"--name",legacy)
        ctx.registered.add(("standalone",legacy))
    versions=(("TENSORFOLD_100","1.0.0"),)
    versions += (("TENSORFOLD_137","1.3.7"),) if row["id"]=="TF1" else (("TENSORFOLD_115","1.1.5"),)
    for key,version in versions:
        value=ctx.installation(key)
        binary=Path(value)
        if binary.is_dir():
            binary=binary/"bin/tensorfold-native"
        root=binary.parent.parent
        ctx.assertion((root/"VERSION").read_text().strip().lstrip("v")==version,"native VERSION mismatch")
        manifest=root/"SHA256SUMS"
        ctx.assertion(manifest.is_file(),"native release lacks SHA256SUMS")
        checked=[]
        for line in manifest.read_text().splitlines():
            if not line.strip():
                continue
            digest,relative=line.split(maxsplit=1)
            path=(root/relative.lstrip(" *")).resolve()
            ctx.assertion(path.is_relative_to(root.resolve()) and path.is_file(),"checksum entry outside release or missing")
            actual=hashlib.sha256()
            with path.open("rb") as source:
                for block in iter(lambda:source.read(1024*1024),b""):
                    actual.update(block)
            ctx.assertion(actual.hexdigest()==digest,"native release checksum mismatch: "+relative)
            checked.append(relative)
        ctx.assertion(checked,"native checksum file empty")
        capabilities=json.loads(ctx.command([binary,"capabilities","--json"]).stdout)
        ctx.assertion(capabilities and version in json.dumps(capabilities),"native capabilities/version mismatch")
        detected=ctx.cli("engine","detect","--path",str(root),"--json")
        ctx.assertion(version in detected.stdout,"engine detect omitted native version")
        reported=ctx.command([binary,"--version"]).stdout
        ctx.assertion(version in reported,"native binary version mismatch")
        # ADR0039 TF1: default-name collision must ask for an explicit name.
        collision=ctx.cli("engine","add",str(root),check=False)
        ctx.assertion(collision.returncode!=0 and "name" in (collision.stdout+collision.stderr).lower(),
                      "native default-name collision did not request an explicit name")
        profile=ctx.register(key)
        listing=json.loads(ctx.cli("engine","list","--json").stdout)
        profiles=[entry for entry in listing['engines'] if entry.get('profile')==profile]
        ctx.assertion(len(profiles)==1 and profiles[0].get('line')=='native' and profiles[0].get('version')==version,
                      "native profile absent from registration list or wrong line/version")
        ctx.assertion(any(entry.get('profile')==legacy for entry in listing['engines']),
                      "legacy Python TensorFold disappeared from engine list")
        evidence[key]=dict(version=version,checksummed_files=checked,capabilities=capabilities,registration=listing)
    return dict(verdict="pass",reason="Pinned native versions detected, checksummed and registered side by side",evidence=evidence)


def tracing_refusals(ctx,evidence):
    from pathlib import Path
    state=ctx.root/"ot11-refused-standalone"
    result=ctx.command([ctx.binary(),"--state-dir",state,"start","standalone",
        "--set","server.observability.tracing.endpoint=http://192.0.2.1:14318/v1/traces",
        "--set","host.observability.tracing.engines=on"],check=False)
    ctx.assertion(result.returncode!=0 and "loopback" in (result.stdout+result.stderr).lower(),"non-loopback engine tracing start not refused")
    evidence["non_loopback"]=dict(exit_code=result.returncode,reason="loopback")
    for key,flags,reason in (
        ("VLLM_034",["--arg=--otlp-traces-endpoint","--arg=http://127.0.0.1:14318/v1/traces"],"reserved"),
        ("SGLANG_0523",["--arg=--enable-trace"],"not accepted here"),
        ("VLLM_034",["--env=OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:14318"],"engine_env_reserved")):
        path=ctx.installation(key)
        result=ctx.cli("engine","add",path,"--name","ot11-refused",*flags,check=False)
        ctx.assertion(result.returncode!=0 and reason in (result.stdout+result.stderr),"reserved tracing profile setting accepted or wrong refusal")
        evidence.setdefault("profile_refusals",[]).append(dict(engine=key,exit_code=result.returncode,
                                                             reason=reason,stdout=result.stdout,stderr=result.stderr))
    return dict(verdict="pass",reason="Non-loopback exporter and reserved engine tracing profile settings refused",evidence=evidence)
