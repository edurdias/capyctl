# Excerpt of vLLM v0.34.0 vllm/v1/engine/async_llm.py (Apache-2.0).
# Source: https://github.com/vllm-project/vllm/blob/v0.34.0/vllm/v1/engine/async_llm.py
# Tag commit: 62d4bc3c7e33b1b6c906e233e6af2d3506c482ca. Verbatim methods in class wrappers.
# T45: CPU and Fake-engine tests are not qualification.
class AsyncLLM(EngineClient):
    async def sleep(
        self, level: int = 1, mode: PauseMode = "abort", reset_connector: bool = True
    ) -> None:
        if level >= 1:
            await self.renderer.clear_mm_cache_async()
        await self.engine_core.sleep_async(level, mode, reset_connector)

        if self.logger_manager is not None:
            self.logger_manager.record_sleep_state(1, level)

