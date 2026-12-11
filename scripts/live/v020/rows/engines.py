"""P3 native-engine lifecycle and Clef decisions (not version certification)."""
import json
import re


ENGINES = ("vllm033", "vllm034", "vllm035", "sglang0522", "sglang0523", "sglang100", "llamacpp110", "tensorfold137")
ROWS = [dict(id="P3-" + engine, priority=3, budget=600,
             criteria="Register, ready, collected and SSE chat, verified stop; deep park/wake on vLLM/SGLang.",
             engine=engine) for engine in ENGINES]
ROWS += [dict(id="P3-decisions-" + engine, priority=3, budget=600,
              criteria="Clef-Flash becomes ready and answers /v1/systemone, then stops with verified exit.",
              engine=engine, decisions=True) for engine in ("sglang0523", "sglang100", "llamacpp110")]

# ADR 0018 amendment A7: the remaining discrete-GPU items before SGLang 1.0.0
# enters VERIFIED, run with the residency named by the row.
ROWS += [dict(id="P3-cycles-sglang100-" + residency.replace("_", "-"), priority=3, budget=1500,
              criteria="Three park/wake cycles on one launch with answers and canaries; the engine "
                       "listener refuses requests without keys; local media files are disabled.",
              engine="sglang100", cycles=residency) for residency in ("deep", "host_backed")]


def document(response):
    body = response.get("body")
    return json.loads(body) if isinstance(body, str) else body


def answered(ctx, response, stream=False):
    ctx.assertion(response.get("status") == 200, "request did not return HTTP 200")
    if stream:
        ctx.assertion(response.get("done") is True, "SSE stream missing terminal [DONE]")
        ctx.assertion(bool(response.get("chunks")), "SSE stream had no chunks")
    else:
        body = document(response)
        ctx.assertion(isinstance(body, dict) and bool(body.get("choices")), "chat response missing choices")
        ctx.assertion(bool(body["choices"][0].get("message")), "chat response missing message")


def stopped(ctx, name):
    ctx.stop(name)
    ctx.assertion(not ctx.owned(name), "stop did not establish owned processes gone")


def passing_canary(ctx, name, restore=True):
    # As in LC15: successful restores journal "restored", not "canary_passed".
    reference = ctx.sql("""SELECT w.generation,w.incarnation,w.kind,w.mismatch_operation_id
        FROM wake_canaries w JOIN runtime_bindings b ON b.deployment_id=w.deployment_id
          AND b.incarnation=w.incarnation AND b.state='live'
        JOIN deployments d ON d.id=w.deployment_id WHERE d.name=?""", (name,))
    ctx.assertion(bool(reference) and all(item["mismatch_operation_id"] is None for item in reference),
                  "current launch lacks a matching canary reference")
    evidence = dict(reference=reference)
    if restore:
        journal = ctx.sql("""SELECT j.state FROM journal_entries j JOIN operations o ON o.id=j.operation_id
            JOIN deployments d ON d.id=o.deployment_id WHERE d.name=? AND o.kind='restore'
            AND o.rowid=(SELECT MAX(o2.rowid) FROM operations o2 WHERE o2.deployment_id=d.id AND o2.kind='restore')""", (name,))
        ctx.assertion(any(item["state"] == "restored" for item in journal),
                      "wake lacks a completed restored journal entry")
        evidence["journal"] = journal
    return evidence


def engine_port(ctx, name):
    # The listener's port from the owned processes' sockets; argv and logs are not read.
    import os
    inodes = set()
    for identity in ctx.owned(name):
        fds = "/proc/%d/fd" % identity["pid"]
        for fd in os.listdir(fds) if os.path.isdir(fds) else ():
            try:
                target = os.readlink(os.path.join(fds, fd))
            except OSError:
                continue
            if target.startswith("socket:["):
                inodes.add(target[8:-1])
    ports = []
    for table in ("/proc/net/tcp", "/proc/net/tcp6"):
        for line in open(table).read().splitlines()[1:]:
            fields = line.split()
            if fields[3] == "0A" and fields[9] in inodes:
                ports.append(int(fields[1].rsplit(":", 1)[1], 16))
    for port in sorted(set(ports)):
        try:
            if unauthenticated(port, "GET", "/v1/models") in (200, 401, 403):
                return port
        except OSError:
            continue
    raise AssertionError("engine listener port not found among %s" % sorted(set(ports)))


def unauthenticated(port, method, path):
    import http.client
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    connection.request(method, path, "{}" if method == "POST" else None, {"Content-Type": "application/json"})
    status = connection.getresponse().status
    connection.close()
    return status


def run_cycles(ctx, row):
    residency = row["cycles"]
    name = row["id"].lower()
    evidence = {"engine": row["engine"], "residency": residency, "cycles": []}
    try:
        ctx.deploy(name, row["engine"], residency=residency)
        ctx.assertion(ctx.status(name).get("observed_state", "").lower() == "ready", "deployment did not establish ready")
        launch = {p["pid"] for p in ctx.owned(name)}
        answered(ctx, ctx.request(name))
        for cycle in range(3):
            parked = ctx.lifecycle("park", name)
            woken = ctx.lifecycle("wake", name)
            response = ctx.request(name)
            answered(ctx, response)
            pids = {p["pid"] for p in ctx.owned(name)}
            if residency == "deep":
                ctx.assertion(pids == launch, "deep wake replaced engine process in cycle %d" % (cycle + 1))
            evidence["cycles"].append(dict(parked=parked, woken=woken, answer=document(response)["choices"][0],
                                           canary=passing_canary(ctx, name, restore=residency == "deep")))
        port = engine_port(ctx, name)
        refusals = {path: unauthenticated(port, method, path) for method, path in
                    (("GET", "/v1/models"), ("POST", "/v1/chat/completions"),
                     ("POST", "/release_memory_occupation"), ("POST", "/resume_memory_occupation"),
                     ("POST", "/update_weights_from_disk"), ("POST", "/flush_cache"))}
        evidence["unauthenticated"] = refusals
        ctx.assertion(all(status in (401, 403) for status in refusals.values()),
                      "engine listener answered a request without keys: %s" % refusals)
        import ast
        resolved = {}
        for line in ctx.logs(name).splitlines():
            if "server_args={" in line:
                resolved = ast.literal_eval(line.split("server_args=", 1)[1].strip())
        ctx.assertion(bool(resolved), "resolved server_args absent from the engine log")
        evidence["allow_local_media_files"] = resolved.get("allow_local_media_files", "absent")
        evidence["kda_dwdp_size"] = resolved.get("kda_dwdp_size", "absent")
        ctx.assertion(evidence["allow_local_media_files"] is False, "allow_local_media_files is not False")
        ctx.assertion(evidence["kda_dwdp_size"] is None, "kda_dwdp_size is not None")
        stopped(ctx, name)
        return dict(verdict="pass", reason="Three cycles, key refusals and media setting passed", evidence=evidence)
    except (AssertionError, ValueError, KeyError, TypeError, TimeoutError) as error:
        return dict(verdict="fail", reason=str(error), evidence=evidence)


def run(ctx, row):
    if row.get("cycles"):
        return run_cycles(ctx, row)
    engine = row["engine"]
    name = row["id"].lower().replace("_", "-")
    decisions = row.get("decisions", False)
    residency = "deep" if not decisions and engine.startswith(("vllm", "sglang")) else "restart_only"
    evidence = {"engine": engine, "requests": []}
    try:
        profile = ctx.register(engine)
        model = "clef" if decisions else ("tensorfold" if engine == "tensorfold137" else "chat")
        extra = {"engine_config": {"context_length": 8192, "max_concurrent_requests": 2}} if engine == "llamacpp110" and not decisions else None
        # ADR0034 / ADR0018 A5-A6: standalone vLLM P3 rows qualify without LMCache.
        if engine in ("vllm034", "vllm035"):
            extra = {"lmcache": "off"}
        ctx.deploy(name, engine, model=model, api="decisions" if decisions else "chat", residency=residency, extra=extra)
        listing = ctx.cli("engine", "list", "--json")
        evidence["registration"] = json.loads(listing.stdout)
        profiles = [entry for entry in evidence["registration"]["engines"] if entry.get("profile") == profile]
        ctx.assertion(len(profiles) == 1, "registered profile absent or duplicated in engine list")
        expected = {"vllm033": "0.33.0", "vllm034": "0.34.0", "vllm035": "0.35.0",
                    "sglang0522": "0.5.22", "sglang0523": "0.5.23", "sglang100": "1.0.0",
                    "llamacpp110": "1.1.0", "tensorfold137": "1.3.7"}.get(engine)
        if expected:
            ctx.assertion(profiles[0].get("version", "").split("+", 1)[0] == expected,
                          "registered engine list missing required stable version " + expected)
        evidence["ready"] = ctx.status(name)
        evidence["rendered"] = ctx.engine_args(name)
        ctx.assertion(bool(ctx.owned(name)), "ready deployment has no owned process evidence")
        ctx.assertion(evidence["ready"].get("observed_state", "").lower() == "ready", "deployment did not establish ready")
        if decisions:
            response = ctx.request(name, path="/v1/systemone", body={"model": name,
                "state": "The customer was billed twice for the same order.",
                "questions": {"billing": {"type": "noul", "instructions": "Is this about billing?"}}})
            evidence["requests"].append(response)
            ctx.assertion(response.get("status") == 200, "decision request failed")
            body = document(response)
            ctx.assertion(isinstance(body, dict) and "billing" in body.get("answers", {}), "decision missing billing answer")
        else:
            for stream in (False, True):
                response = ctx.request(name, stream=stream, body={"model": name,
                    "messages": [{"role": "user", "content": "Reply with one short greeting."}], "max_tokens": 32, "stream": stream})
                answered(ctx, response, stream)
                evidence["requests"].append(response)
            if residency == "deep":
                before = ctx.owned(name)
                event_offset = len(ctx.events())
                ctx.lifecycle("park", name)
                evidence["parked"] = ctx.status(name)
                ctx.assertion(evidence["parked"].get("observed_state", "").lower() == "parked", "parked state absent")
                ctx.assertion(bool(ctx.owned(name)), "deep park exited engine instead of retaining launch")
                ctx.lifecycle("wake", name)
                after = ctx.owned(name)
                ctx.assertion({p["pid"] for p in before} == {p["pid"] for p in after}, "deep wake replaced engine process")
                response = ctx.request(name)
                answered(ctx, response)
                evidence["requests"].append(response)
                events = ctx.events()[event_offset:]
                evidence["events"] = events
                evidence["canary"] = passing_canary(ctx, name)
        stopped(ctx, name)
        return dict(verdict="pass", reason="Lifecycle and endpoint assertions passed", evidence=evidence)
    except (AssertionError, ValueError, KeyError, TypeError) as error:
        return dict(verdict="fail", reason=str(error), evidence=evidence)
