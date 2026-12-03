# Status: Close server state on graceful stop — 2026-12-03 (branch `fix/server-clean-stop`)

I fixed issue #373 under SPEC §§4.3, 13.2 (T04, T17, T33). After a graceful stop, I can inspect an initialized server with preflight without first restarting it to recover a leftover log. A refused server start also closes any state it opened. I release the host administration callback cycle on normal and error returns. I keep state ownership until its connections close, without changing protocols, durable state, engine retention, drain bounds or exit statuses.

I added process tests for graceful server stops, committed state in the main database, accepted preflight results after stopping, and recovery after SIGKILL. I check closure after a refused start and while a management event stream remains open. I strengthened the existing active-session, streaming-drain and retained-engine test, and added ownership-release regressions for the server and host. CPU and Fake-engine tests are not qualification; I have not qualified a native engine with this change.

Before the fix, I reproduced a 2,406,112-byte WAL after SIGTERM. After the fix, I observed clean WAL closure, the latest committed state in the main database, and accepted server preflight results across two starts. With the same 25 ms process-exit polling, the initial stop took 25.202 ms before and 25.177 ms after; both reported 1 ms of shutdown work and stayed below the five-second test bound.

# Release note: Fixes

- **A graceful server stop closes its state cleanly.** I can run `capyctl preflight --role server` against initialized state after stopping a server with 0.2.2 or newer and get a definite answer. A refused start also closes any state it opened. A server stopped by an older version can still leave a nonempty WAL and report exit 28 until a normal start recovers it. I leave that log intact; a subsequent graceful stop with the fixed version closes it. Engines keep running across a role stop.
