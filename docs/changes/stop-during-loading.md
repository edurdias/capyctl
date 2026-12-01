# Status: Stop during model loading — 2026-11-30 (branch `fix/stop-during-loading`)

Issue #300 amends SPEC §6.3, §6.4 and T10: an operator's accepted stop sets the
desired state to stopped immediately and prevents the interrupted initialization
from admitting requests, becoming ready or activating again. Once the launch has
a recorded process identity and live ownership is verified, the owned process
group is stopped with the usual grace and escalation, without waiting for model
readiness. Runtime, endpoint and resource accounting remains until the owned
workers and descendants are verified gone.

A launch without recorded, verifiable ownership retains its accounting and a
visible `administrative_stop_deferred` operation until cleanup can proceed.
Older host peers that cannot interrupt initialization retain their existing
deferral until initialization settles. The management acceptance response and
CLI status explain the deferral and the older-host limitation; accepting a stop
is not evidence that memory has been released. The lifecycle guides describe the
same distinction.

The T10 regression first failed because an accepted loading stop still reported
desired state ready. CPU coverage now exercises the embedded path, authenticated
remote ownership, every member of a multi-node group, a recorded local API and
worker group, sleeping and deep-parked wakes, interrupted wake canaries, role
drains, delete-with-stop, restart adoption, duplicate stops and starts racing a
stop. It checks both exact gone evidence and retained accounting when exit is
unproven, keeps the no-recorded-process deferral test, and covers an older peer
that cannot interrupt initialization. Acceptance and status tests cover the
operator's explanation. Ownership is rechecked by the existing process tools
before signaling; the server never inspects or kills a remote process itself.
CPU and Fake-engine tests are not live qualification.
A live recheck is required: stop a loading SGLang 0.5.22 restart-only deployment,
confirm the owned processes exit without reaching readiness, record the delay
from acknowledgement and ownership verification to verified exit, and confirm
that the delay is bounded by the ownership-check interval, configured stop grace
and five-second exit-proof window. Status should show desired stopped at once,
observed starting or stopping until verified exit, then stopped; every recorded
engine process and GPU allocation must be absent before its charge is released.
Repeat through a remote host and check the explicit deferral with an older peer;
missing or unverifiable ownership must retain its charge without signaling an
unrelated process. No live qualification is claimed by this change.

# Release note: Fixes

- **Stop a model while it is loading.** An accepted stop immediately disables
  automatic activation and terminates the engine as soon as its recorded
  ownership is verified, without waiting for readiness. The CLI explains a
  deferred stop, including when an older host must finish initialization first;
  memory remains counted until the engine is verified gone.
