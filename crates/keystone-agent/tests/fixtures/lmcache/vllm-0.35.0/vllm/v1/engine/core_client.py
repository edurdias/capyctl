# Excerpt of vLLM v0.35.0 vllm/v1/engine/core_client.py (Apache-2.0).
# Source: https://github.com/vllm-project/vllm/blob/v0.35.0/vllm/v1/engine/core_client.py
# Tag commit: 4cc0dd4cb95e7cbe783e2532778520cfda95b914. Verbatim methods in class wrappers.
# T45: CPU and Fake-engine tests are not qualification.
class AsyncMPClient(MPClient):
    async def sleep_async(
        self, level: int = 1, mode: PauseMode = "abort", reset_connector: bool = True
    ) -> None:
        await self.call_utility_async("sleep", level, mode, reset_connector)
