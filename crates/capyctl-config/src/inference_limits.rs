//! SPEC §10 / ADR 0036 §10: bounds shared by standalone and enrolled ingress.

/// A peer that has not negotiated body limits keeps the original 8 MiB bound.
pub const LEGACY_BODY_BYTES: u64 = 8 * 1024 * 1024;
/// The default router body and aggregate host body-byte budget.
pub const DEFAULT_BODY_BYTES: u64 = 64 * 1024 * 1024;
/// Never exceed the old ingress's aggregate exposure: 64 requests × 8 MiB.
/// The host now reserves bytes across requests, rather than multiplying this
/// ceiling by its request concurrency. Parsed JSON adds proportional working
/// memory; this is a body-byte bound, not a claim about process RSS.
pub const MAX_BODY_BYTES: u64 = 512 * 1024 * 1024;
/// Generated model (at most 256 bytes, escaped), stream/options, salt and request
/// ID replacements. This allowance is per active ingress request, never client
/// payload credit; the authenticated router supplies the original body charge.
pub const MAX_WIRE_OVERHEAD_BYTES: u64 = 4096;
