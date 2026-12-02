# Excerpt of vLLM v0.34.0 vllm/v1/engine/core_client.py (Apache-2.0).
# Source: https://github.com/vllm-project/vllm/blob/v0.34.0/vllm/v1/engine/core_client.py
# Tag commit: 62d4bc3c7e33b1b6c906e233e6af2d3506c482ca. Verbatim methods in class wrappers.
# T45: CPU and Fake-engine tests are not qualification.
class AsyncMPClient(MPClient):
    async def sleep_async(
        self, level: int = 1, mode: PauseMode = "abort", reset_connector: bool = True
    ) -> None:
        await self.call_utility_async("sleep", level, mode, reset_connector)

