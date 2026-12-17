# Excerpt of LMCache v0.6.0rc1 lmcache/v1/common/custom_types.py (Apache-2.0), kept for Keystone source-recognition tests.
# Source: https://github.com/LMCache/LMCache/blob/v0.6.0rc1/lmcache/v1/common/custom_types.py
# Tag commit: 521ac9cd6b92926a92ae84e8b5d4ce5b7a63474e. CPU and Fake-engine tests are not qualification.

@dataclass(order=True, frozen=True)
class IPCCacheServerKey:
    """Cache key for the IPC (multiprocess) protocol.

    The request client sends this key when accessing cached KV data.

    The client sends token_bytes, start, end, and request_id (all required).
    The server computes chunk hashes via TokenHasher and converts to
    ObjectKey for storage operations using ipc_key_to_object_keys().

    ``token_bytes`` is packed by :mod:`lmcache.v1.common.token_codec`
    (see there for the layout and why no chunk hash changes). It replaced a
    ``token_ids`` tuple in place, so client and server must be upgraded
    together.

    A client may instead send ``chunk_hashes``: the server's rolling blake3
    chunk hashes (:class:`TokenHasher` with ``hash_algorithm="blake3"``) of
    every complete chunk in ``[0, end)``, concatenated, with ``token_bytes``
    empty. The server then neither decodes nor hashes tokens.

    The request_id field is for session tracking and is NOT included
    in equality/hash comparisons (two keys with same content but different
    request_ids are considered equal for cache purposes).
    """

    model_name: str
    world_size: int
    worker_id: int | None

    token_bytes: bytes  # packed big-endian uint32, one word per token
    start: int
    end: int

    # === Session tracking (not part of cache identity) ===
    request_id: str = field(compare=False)

    # === Per-user isolation salt (part of cache identity) ===
    # msgspec encodes dataclasses as maps, so forward wire compatibility
    # works by field name: an old payload without ``cache_salt`` decodes
    # on new code using the default "". Placing the field last is a style
    # choice — all defaulted fields must come after non-defaulted ones.
    #
    # Invariant: must not contain ``@``, ``/``, ``\``, or NUL, and
    # must be <= 128 chars — same rationale as ObjectKey (see
    # ObjectKey.cache_salt). Validated in __post_init__.
    cache_salt: str = ""

    # Request-scoped LMCache configuration passed across the IPC boundary.
    # It is metadata, not part of cache identity.
    request_configs: dict[str, Any] | None = field(default=None, compare=False)

    # Client-computed chunk hashes of [0, end), CHUNK_HASH_BYTES each, sent
    # instead of token_bytes. Defaulted, so payloads without it decode to b"".
    chunk_hashes: bytes = b""

    # Duplicated from ObjectKey — cannot import ObjectKey here due to
    # circular dependency (api.py imports IPCCacheServerKey).
    _SALT_FORBIDDEN_CHARS = frozenset("@/\\\x00")
    _SALT_MAX_LEN = 128

    def __post_init__(self) -> None:
        if len(self.token_bytes) % TOKEN_STRIDE:
            raise ValueError(
                f"token_bytes of {len(self.token_bytes)} byte(s) is not a "
                f"whole number of {TOKEN_STRIDE}-byte token ids"
            )
        if self.chunk_hashes and self.token_bytes:
            raise ValueError("a key carries either token_bytes or chunk_hashes")
        if len(self.chunk_hashes) % CHUNK_HASH_BYTES:
            raise ValueError(
                f"chunk_hashes of {len(self.chunk_hashes)} byte(s) is not a "
                f"whole number of {CHUNK_HASH_BYTES}-byte hashes"
            )
        bad = self._SALT_FORBIDDEN_CHARS & set(self.cache_salt)
        if bad:
            raise ValueError(
                f"cache_salt must not contain {bad!r} (got {self.cache_salt!r})"
            )
        if len(self.cache_salt) > self._SALT_MAX_LEN:
            raise ValueError(
                f"cache_salt exceeds max length {self._SALT_MAX_LEN} "
                f"(got {len(self.cache_salt)})"
            )

    @classmethod
    def from_token_ids(
        cls,
        model_name: str,
        world_size: int,
        worker_id: int | None,
        token_ids: Sequence[int],
        start: int = 0,
        end: int = 0,
        request_id: str = "",
        cache_salt: str = "",
        request_configs: dict[str, Any] | None = None,
    ) -> "IPCCacheServerKey":
        """Create a key from unpacked token ids.

        The canonical way to build a key from a token list: it owns the
        packing so callers never handle :mod:`token_codec` themselves.

        Args:
            model_name: Model the key belongs to.
            world_size: Number of TP workers.
            worker_id: Worker the key is scoped to, or ``None`` for all.
            token_ids: The token sequence.
            start: Start token index of the key's range.
            end: End token index of the key's range (exclusive).
            request_id: Request the key belongs to.
            cache_salt: Per-user isolation salt.
            request_configs: Optional LMCache request configs.

        Returns:
            The key, with ``token_ids`` packed into ``token_bytes``.
        """
        return cls(
            model_name=model_name,
            world_size=world_size,
            worker_id=worker_id,
            token_bytes=pack_token_ids(token_ids),
            start=start,
            end=end,
            request_id=request_id,
            cache_salt=cache_salt,
            request_configs=request_configs,
        )

    @classmethod
    def from_chunk_hashes(
        cls,
        model_name: str,
        world_size: int,
        worker_id: int | None,
        chunk_hashes: Sequence[bytes],
        start: int = 0,
        end: int = 0,
        request_id: str = "",
        cache_salt: str = "",
        request_configs: dict[str, Any] | None = None,
    ) -> "IPCCacheServerKey":
        """Create a key from client-computed chunk hashes.

        Args:
            model_name: Model the key belongs to.
            world_size: Number of TP workers.
            worker_id: Worker the key is scoped to, or ``None`` for all.
            chunk_hashes: Rolling blake3 hashes of every complete chunk in
                ``[0, end)``, in order, as the server's ``TokenHasher``
                computes them.
            start: Start token index of the key's range.
            end: End token index of the key's range (exclusive).
            request_id: Request the key belongs to.
            cache_salt: Per-user isolation salt.
            request_configs: Optional LMCache request configs.

        Returns:
            The key, with the hashes concatenated into ``chunk_hashes``.
        """
        return cls(
            model_name=model_name,
            world_size=world_size,
            worker_id=worker_id,
            token_bytes=b"",
            start=start,
            end=end,
            request_id=request_id,
            cache_salt=cache_salt,
            request_configs=request_configs,
            chunk_hashes=b"".join(chunk_hashes),
        )

    @property
    def num_tokens(self) -> int:
        """How many tokens this key describes.

        The number of token ids it carries, or for a chunk-hash key, ``end``
        (its hashes cover the complete chunks of ``[0, end)``).
        """
        if self.chunk_hashes:
            return self.end
        return num_packed_tokens(self.token_bytes)

    def check_chunk_hash_count(self, chunk_size: int) -> None:
        """Check that ``chunk_hashes`` holds one hash per complete chunk.

        A key carrying client-computed chunk hashes must have exactly one
        for every complete chunk of ``[0, end)``. Any other count means the
        client chunked the prompt differently (for example with another chunk
        size), and its hashes would name the wrong positions.

        Args:
            chunk_size: The server's chunk size for the key's registration.

        Raises:
            ValueError: If the key carries chunk hashes and their count is
                not ``end // chunk_size``.
        """
        if not self.chunk_hashes:
            return
        count = len(self.chunk_hashes) // CHUNK_HASH_BYTES
        if count != self.end // chunk_size:
            raise ValueError(
                f"key carries {count} chunk hash(es) for [0, {self.end}); "
                f"expected {self.end // chunk_size} with the server's chunk "
                f"size {chunk_size}"
            )

    def split_chunk_hashes(self) -> list[bytes]:
        """Return ``chunk_hashes`` as one bytes object per chunk."""
        hashes = self.chunk_hashes
        return [
            hashes[offset : offset + CHUNK_HASH_BYTES]
            for offset in range(0, len(hashes), CHUNK_HASH_BYTES)
        ]

    def no_worker_id_version(self) -> "IPCCacheServerKey":
        """Create a copy with worker_id=None for lookup requests."""
        return IPCCacheServerKey(
            model_name=self.model_name,
            world_size=self.world_size,
            worker_id=None,
            token_bytes=self.token_bytes,
            start=self.start,
            end=self.end,
            request_id=self.request_id,
            cache_salt=self.cache_salt,
            request_configs=self.request_configs,
            chunk_hashes=self.chunk_hashes,
        )

    def has_unfull_chunk(self, chunk_size: int) -> bool:
        """Return whether this key's range ends with an unfull chunk.

        An ``end`` that is not a multiple of ``chunk_size`` addresses the
        unfull chunk ``[floor(end / chunk_size) * chunk_size, end)`` as the
        range's last chunk. Only the LMCache-driven transfer path stores and
        loads unfull chunks; other paths floor ``end``. A key carrying
        ``chunk_hashes`` has hashes for complete chunks only, so it never
        addresses an unfull chunk and its ``end`` is floored too.

        Args:
            chunk_size: The LMCache chunk size in tokens.

        Returns:
            True when ``end`` is not a multiple of ``chunk_size`` and the key
            carries tokens.
        """
        return not self.chunk_hashes and self.end % chunk_size != 0
