# Excerpt of vLLM v0.35.0 vllm/entrypoints/serve/dev/sleep/api_router.py (Apache-2.0).
# Source: https://github.com/vllm-project/vllm/blob/v0.35.0/vllm/entrypoints/serve/dev/sleep/api_router.py
# Tag commit: 4cc0dd4cb95e7cbe783e2532778520cfda95b914. Verbatim methods in class wrappers.
# T45: CPU and Fake-engine tests are not qualification.
@router.post("/sleep")
async def sleep(
    raw_request: Request,
    level: Annotated[int, Query(ge=0, le=2)] = 1,
    mode: Annotated[PauseMode, Query()] = "abort",
    reset_connector: Annotated[bool, Query()] = True,
) -> JSONResponse:
    with sleep_mode_operation_metrics().record("sleep"):
        await engine_client(raw_request).sleep(level, mode, reset_connector)
    return JSONResponse(content={"status": "sleeping", "level": level})
