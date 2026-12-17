# Excerpt of LMCache v0.5.8 lmcache/cli/commands/server.py (Apache-2.0), kept for Keystone source-recognition tests.
# Source: https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/cli/commands/server.py
# Tag commit: 651617efcd556edf27387b646997869a2805fad2. CPU and Fake-engine tests are not qualification.

class ServerCommand(BaseCommand):
    def name(self) -> str:
        """Return the subcommand name.

        Returns:
            The string ``"server"``.
        """
        return "server"
    def add_arguments(self, parser: argparse.ArgumentParser) -> None:
        """Add server-specific arguments to the parser.

        Composes argument groups from the multiprocess, storage manager,
        HTTP frontend, Prometheus, and telemetry config modules.
        Silently skips argument registration when server dependencies
        (e.g. CUDA extensions) are not installed; ``execute`` will then
        print an actionable error.

        Args:
            parser: The ``ArgumentParser`` for this subcommand.
        """
        try:
            # First Party
            from lmcache.v1.distributed.config import add_storage_manager_args
            from lmcache.v1.mp_observability.config import add_observability_args
            from lmcache.v1.multiprocess.config import (
                add_coordinator_args,
                add_http_frontend_args,
                add_mp_server_args,
                add_p2p_args,
            )

            add_mp_server_args(parser)
            add_p2p_args(parser)
            add_storage_manager_args(parser)
            add_http_frontend_args(parser)
            add_observability_args(parser)
            add_coordinator_args(parser)
        except ImportError as e:
            logger.warning(
                "lmcache-cli (lightweight) detected (%s); install the full "
                "lmcache package to use 'server' and 'bench'.",
                e,
            )
            return

