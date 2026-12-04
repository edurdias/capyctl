# Desktop status contract fixtures

These JSON files are the v1 desktop contract in ADR 0046, not captured engine
output. Management tests deserialize every projection and compare equivalent
source states to production serialization; CLI tests exercise text and JSON.
Tests keep these fixtures in step with the code, including the excluded-data
boundary. Unknown states are intentional forward-compatibility cases.

Projection cases: nothing-deployed, serving, loading, parked, refused-start,
failed-start, host-offline (server with two hosts), unknown-state, and
observations-missing. A parked deployment uses start labelled Wake.
`manage.json` has the same serving state under a manage grant; its actions are
identical to the admin/session serving projection because manage may submit all
four desktop verbs. State hints remain independent of the credential's scope.

Every projection includes the stable `controller.installation_id`, per-host
`eligible_for_start` / `start_refusal_code`, per-domain `outside_use`, deployment
`engine_kind` / `api`, and nullable `operation.started_at_ms`. Outside use is an
attributed scalar, never process identities or a derived free-memory estimate.
These fixtures intentionally show unavailable attribution, not a guessed zero;
unit tests separately cover qualified zero, nonzero and bounded remainders.
The built-in NVIDIA collector reports compute processes only, so it cannot
certify complete domain attribution; it and current unified/host-RAM/legacy
reports intentionally remain unavailable.
The loading operation was accepted at 1799999998000 ms (including queue time).
The installation ID is the store's existing durable event incarnation ULID;
ordinary restart preserves it and state re-initialization changes it. No store
migration is required. The unreleased contract remains schema version 1.

Watch records: snapshot, status, resync, disconnected, heartbeat. These pin the
implemented P2 NDJSON envelopes. Every projection advertises watch true.
`status` and `snapshot` carry the complete projection, never patches or raw SSE
event payloads; cursor/time and fixed problem text stay in the outer envelope.
P4 adds read/operate/manage grants. Read advertises no actions, operate advertises
start/park/stop, and manage, admin and sessions advertise those plus delete.
Deployment hints include delete for every credential; instances never do.
Projection fixture equivalence belongs to SPEC T59, watch envelopes to T60,
and grant authority and lifecycle coverage to T61.
