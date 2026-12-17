# Excerpt of LMCache v0.6.0rc1 lmcache/integration/vllm/lmcache_mp_connector.py (Apache-2.0), kept for Keystone source-recognition tests.
# Source: https://github.com/LMCache/LMCache/blob/v0.6.0rc1/lmcache/integration/vllm/lmcache_mp_connector.py
# Tag commit: 521ac9cd6b92926a92ae84e8b5d4ce5b7a63474e. CPU and Fake-engine tests are not qualification.

class LMCacheMPConnector(KVConnectorBase_V1, SupportsHMA):
    """
    The connector for LMCache multi-process mode.

    Extra configs (kv_transfer_config.extra_config):

    Multi-server deployment:
    - lmcache.mp.server_urls: server URL list or comma-separated string,
      e.g. "grpc://host1:6667,grpc://host2:6667".

    Single-server deployment:
    - lmcache.mp.host: the host of the LMCache server, e.g. "127.0.0.1" or
      "grpc://127.0.0.1" (default "grpc://localhost"). The final URL is
      "{host}:{port}". If no transport scheme is provided, "grpc://" is
      automatically prepended.
    - lmcache.mp.port: the port of the LMCache server.

    - lmcache.mp.mq_timeout: timeout (seconds) for message queue requests.
    - lmcache.mp.chunk_size: optional client-side minimum chunk size.
    - lmcache.mp.worker_set_id: optional worker set ID used for registration.
