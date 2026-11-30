# Status: Preserve protected engine log formatter arguments — 2026-11-30 (branch `fix/log-scrubber-record-args`)

Fixes #287 under SPEC §13.3 (T21, T37). SGLang's protected log scrubber no longer replaces each record's arguments with `None`. It scrubs messages and string arguments while retaining tuples, mappings and numeric values, so access formatters can unpack their five arguments and ordinary percent-style formatters still work. A final formatting pass scrubs exception text, object arguments and credentials assembled during interpolation; Python stream scrubbing and the shared engine log writer remain in place.

The CPU regression failed before the fix because a no-argument record had `args=None`, and passes after the fix. It covers message, positional and mapping credentials, numeric formatting, no-argument records, a five-argument access formatter without Uvicorn, exception text on an independent stream, object arguments and credentials assembled across arguments. All 414 runtime Python tests passed through `scripts/ci-local.sh --only runtime`, including its pinned memory-saver fixture (37 seconds).

The other runtime entries and guards contain no equivalent log-record argument rewrite: vLLM's protected entry and key guard leave logging records alone. TensorFold, llama.cpp and custom engines have no separate Python logging wrapper under `runtime/`; their output uses the shared launcher's redacting pipe writer, which does not manipulate Python records.

CPU and Fake-engine tests are not qualification. A live SGLang check must show successful metrics scrapes and requests with intact access lines and no formatter `TypeError` or logging-error traceback in the private engine log. Credential redaction must remain effective.

# Release note: Fixes

- **SGLang access logging.** Protected log scrubbing preserves access formatter arguments, avoiding logging-error tracebacks on metrics scrapes and requests while retaining credential redaction.
