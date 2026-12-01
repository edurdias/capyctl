# Status: LMCache through sleep compatibility guards — 2026-11-30 (branch `port/lmcache-through-sleep`)

I ported the ADR 0034 destructive-sleep compatibility guard and corrected held-KV accounting. A known destructive vLLM sleep chain refuses required LMCache with `lmcache_unavailable:sleep_clears_cache`; automatic caching turns off without changing the parking residency. Engine-driven transfer reserves zero held engine KV, while LMCache-driven restart parking retains its existing reserve and release guards. I added T45 source-shape, admission and embedded/enrolled accounting regressions and browser refusal wording.

I ported only the LMCache half of the 0.5.7 source audit: identity-backed salt must survive construction, replacement and lookup; the SGLang key factory must pass the supplied salt into its returned key. I retained 0.5.6 and added the versioned real-source fixtures and dropped-salt regressions (T45). I left the TensorRT-LLM frontend, MPI, installation and certification work on the old branch because that engine is outside this release. No store migration is needed; ADR 0034 retains main’s schema v61 history.

I also ported prompt enrolled-host refusal handling: private-ingress provisioning accepts only the existing closed LMCache refusal categories, settles the start with its typed reason, and keeps the authenticated session. I added T45/T34 session and coordinator regressions; unknown categories remain denied. The recorded 555.85-second refusal hang still needs a live rerun.

I retain the recorded LC15 failure: every post-sleep lookup missed, 5 GiB of discarded GPU KV was incorrectly charged as held, and the parked host footprint exceeded its bound by 677 MB. These changes are compatibility guards, not version certification. CPU and Fake-engine tests are not qualification. I have not run live engines; LC13–LC16 still owe post-sleep hits, answer and salt isolation, store-race correctness, endurance, footprint and latency bounds, and the enrolled-host wake canary.

# Release note: Fixes

- **LMCache 0.5.7 source compatibility.** Installation checks recognize identity-backed salts and SGLang’s key factory only when each hop preserves cache isolation. This does not certify an engine version.
- **LMCache sleep safety.** An engine known to erase its external cache on sleep refuses required LMCache or disables automatic caching. Engine-driven caching no longer reserves GPU KV that the server never mapped.
- **Prompt enrolled-host refusals.** Required LMCache admission failures settle without dropping the host session.
