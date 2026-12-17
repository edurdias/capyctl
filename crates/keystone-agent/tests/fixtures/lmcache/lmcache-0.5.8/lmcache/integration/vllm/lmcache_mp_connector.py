# Excerpt of LMCache v0.5.8 lmcache/integration/vllm/lmcache_mp_connector.py (Apache-2.0), kept for Keystone source-recognition tests.
# Source: https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/integration/vllm/lmcache_mp_connector.py
# Tag commit: 651617efcd556edf27387b646997869a2805fad2. CPU and Fake-engine tests are not qualification.

class LMCacheMPConnector(KVConnectorBase_V1, SupportsHMA):
    def reset_cache(self) -> bool | None:
        """Request a best-effort LMCache MP cache clear from the scheduler.

        Active request trackers are preserved. Backing servers retain objects
        protected by in-flight read or write locks.

        Returns:
            True when every MP server answers the clear, False on timeout or
            RPC failure, and None for worker-role connectors.
        """
        if self.role != KVConnectorRole.SCHEDULER:
            return None

        return self.scheduler_adapter.reset_cache()

