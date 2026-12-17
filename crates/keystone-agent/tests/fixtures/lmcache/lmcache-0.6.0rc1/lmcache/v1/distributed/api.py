# Excerpt of LMCache v0.6.0rc1 lmcache/v1/distributed/api.py (Apache-2.0), kept for Keystone source-recognition tests.
# Source: https://github.com/LMCache/LMCache/blob/v0.6.0rc1/lmcache/v1/distributed/api.py
# Tag commit: 521ac9cd6b92926a92ae84e8b5d4ce5b7a63474e. CPU and Fake-engine tests are not qualification.

from lmcache.v1.common.custom_types import IPCCacheServerKey

@dataclass(frozen=True)
class ObjectKeyIdentity:
    """Matching fields shared by local objects and internal wire messages."""

    chunk_hash: bytes
    kv_rank: int
    model_name: str
    object_group_id: int = 0
    cache_salt: str = ""
    tags: Mapping[str, str] = field(default_factory=dict)

    def __post_init__(self) -> None:
        if "@" in self.model_name:
            raise ValueError("model_name must not contain '@'")
        if self.object_group_id < 0:
            raise ValueError("object_group_id must be >= 0")
        if any(char in self.cache_salt for char in "@/\\\x00"):
            raise ValueError("cache_salt must not contain '@', '/', '\\' or NUL")
        if len(self.cache_salt) > 128:
            raise ValueError("cache_salt exceeds max length 128")
        validate_identity_tags(self.tags)
        object.__setattr__(self, "tags", freeze_dict(self.tags, sort_keys=True))


@dataclass(frozen=True, init=False)
class ObjectKey:
    """
    The unique identifier for an object in the distributed storage manager
    """

    identity: ObjectKeyIdentity

    extra_attributes: dict[str, object] = field(
        default_factory=dict, compare=False, repr=False
    )
    """Request-scoped metadata exposed to L2 adapters.

    This field is excluded from equality, hashing, and ``repr``.
    Upstream modules may enrich it before dispatch.
    L1 managers and L2 adapters should not mutate it.
    """

    def __init__(
        self,
        chunk_hash: bytes | None = None,
        model_name: str | None = None,
        kv_rank: int | None = None,
        object_group_id: int | None = None,
        cache_salt: str | None = None,
        *,
        identity: ObjectKeyIdentity | None = None,
        extra_attributes: dict[str, object] | None = None,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Build a key from its identity or the existing flat constructor.

        Explicit flat fields override the supplied identity. This also retains
        ``dataclasses.replace(key, object_group_id=...)`` and other flat field
        replacements used by existing consumers.

        Args:
            chunk_hash: Content hash; required without ``identity``.
            model_name: Model name; required without ``identity``.
            kv_rank: Packed KV rank; required without ``identity``.
            object_group_id: Object group; defaults to 0 without an identity.
            cache_salt: Isolation salt; defaults to empty without an identity.
            identity: Immutable identity providing fields not supplied explicitly.
            extra_attributes: Request-scoped metadata exposed to L2 adapters,
                shallow-copied so the key can be enriched independently.
            tags: Additional matching dimensions for the flat constructor.

        Raises:
            TypeError: A required flat field is missing without ``identity``.
            ValueError: An identity field violates its invariant.
        """
        if identity is None:
            if chunk_hash is None or model_name is None or kv_rank is None:
                raise TypeError("chunk_hash, model_name and kv_rank are required")
            identity = ObjectKeyIdentity(
                chunk_hash=chunk_hash,
                model_name=model_name,
                kv_rank=kv_rank,
                object_group_id=object_group_id if object_group_id is not None else 0,
                cache_salt=cache_salt if cache_salt is not None else "",
                tags=tags if tags is not None else {},
            )
        elif (
            chunk_hash is not None
            or model_name is not None
            or kv_rank is not None
            or object_group_id is not None
            or cache_salt is not None
            or tags is not None
        ):
            identity = replace(
                identity,
                chunk_hash=chunk_hash
                if chunk_hash is not None
                else identity.chunk_hash,
                model_name=model_name
                if model_name is not None
                else identity.model_name,
                kv_rank=kv_rank if kv_rank is not None else identity.kv_rank,
                object_group_id=(
                    object_group_id
                    if object_group_id is not None
                    else identity.object_group_id
                ),
                cache_salt=cache_salt
                if cache_salt is not None
                else identity.cache_salt,
                tags=tags if tags is not None else identity.tags,
            )
        object.__setattr__(self, "identity", identity)
        object.__setattr__(
            self,
            "extra_attributes",
            dict(extra_attributes) if extra_attributes is not None else {},
        )

    def __hash__(self) -> int:
        """Hash the identity, computing it at most once per object.

        Returns:
            The hash of ``identity``; ``extra_attributes`` never contributes.

        Note:
            The value is kept as a non-field instance attribute, so it stays
            out of ``repr``, equality, ``dataclasses.fields`` and msgspec
            encoding. It is set lazily because msgspec decoding bypasses
            ``__init__``.
        """
        # A miss is the common first call, so avoid raising KeyError for it.
        value = self.__dict__.get(_OBJECT_KEY_HASH_ATTR)
        if value is None:
            value = hash(self.identity)
            self.__dict__[_OBJECT_KEY_HASH_ATTR] = value
        return value

    def __getstate__(self) -> dict[str, object]:
        """Return the pickling and copying state without the kept hash.

        Returns:
            The instance attributes except the kept hash value.

        Note:
            ``str`` and ``bytes`` hashes differ between processes, so a kept
            hash must never travel with a pickled key.
        """
        state = dict(self.__dict__)
        state.pop(_OBJECT_KEY_HASH_ATTR, None)
        return state

    @property
    def chunk_hash(self) -> bytes:
        """Read chunk_hash from the identity."""
        return self.identity.chunk_hash

    @property
    def model_name(self) -> str:
        """Read model_name from the identity."""
        return self.identity.model_name

    @property
    def cache_salt(self) -> str:
        """Read cache_salt from the identity."""
        return self.identity.cache_salt

    @property
    def kv_rank(self) -> int:
        """Read kv_rank from the identity."""
        return self.identity.kv_rank

    @property
    def object_group_id(self) -> int:
        """Read object_group_id from the identity."""
        return self.identity.object_group_id

    def to_encoded_object_key(self) -> "EncodedObjectKey":
        """Return the JSON-safe :class:`EncodedObjectKey` projection."""
        return EncodedObjectKey(
            chunk_hash_hex=self.chunk_hash.hex(),
            model_name=self.model_name,
            kv_rank=self.kv_rank,
            object_group_id=self.object_group_id,
            cache_salt=self.cache_salt,
            tags=self.identity.tags,
        )

    @staticmethod
    def IntHash2Bytes(chunk_hash: int) -> bytes:
        # NOTE: this is only used by tests
        return chunk_hash.to_bytes(4, byteorder="big")

    @staticmethod
    def Bytes2IntHash(chunk_hash: bytes) -> int:
        # NOTE: this is only used by tests
        return int.from_bytes(chunk_hash, byteorder="big") & ((1 << 64) - 1)

    @staticmethod
    def ComputeKVRank(
        world_size: int,
        global_rank: int,
        local_world_size: int,
        local_rank: int,
    ) -> int:
        """
        Compute the kv_rank from world_size and worker_id

        Args:
            world_size (int): The total number of workers (include TP + PP)
            global_rank (int): The global worker id (from 0 to world_size - 1)
            local_world_size (int): The local world size (for local node),
                should NOT be greater than 8
            local_rank (int): The local world rank (for local node)

        Returns:
            The special KV rank (bitmap) used by the objectkey

        Example:
            In the case of TP=4, PP=2, the TP worker 1 on node 1 has:
            - world_size = 8
            - global_rank = 5
            - local_world_size = 4
            - local_rank = 1

            The output KV rank is the bitmap:
            +--head--+
            |00000000|
            |00000000|
            |00000000|
            |00000000| layers
            |00001100|
            |00001100|
            |00001100|
            |00001100|
            +--------+
        """
        # TODO(ApostaC): in the long run, we want to have the above bitmap based
        # representation for asymmetric parallelism (e.g., sharing across different
        # TP/PP settings).
        # For now, let's have a simple implementation that just
        # differentiate between different parallel setups

        # For each number, we use 8-bit, and pack them together
        return (
            (world_size << 24)
            | (global_rank << 16)
            | (local_world_size << 8)
            | local_rank
        )

    @staticmethod
    def WorldSizeFromKVRank(kv_rank: int) -> int:
        """Recover the world size :meth:`ComputeKVRank` packed into a rank.

        Args:
            kv_rank: A ``kv_rank`` produced by :meth:`ComputeKVRank`.

        Returns:
            The parallel setup's world size (TP x PP).
        """
        return (kv_rank >> 24) & 0xFF


def ipc_key_to_object_keys(
    ipc_key: "IPCCacheServerKey",
    chunk_hashes: list[bytes],
    object_group_ids: list[int],
    shard_replication_desc: ShardReplicationDesc,
    chunk_size: int | None = None,
) -> list[list[ObjectKey]]:
    """
    Convert a single IPCCacheServerKey and its chunk hashes to per-object-group
    lists of ObjectKey.

    When the ipc_key's worker_id is None, each chunk hash is exploded into
    multiple ObjectKeys (one per worker in world_size, or one per token shard
    per ``tp_replicas`` ranks for a replicated group; see
    :func:`_lookup_kv_ranks`).

    ``cache_salt`` is read directly from ``ipc_key`` so the produced
    ObjectKeys are per-user isolated whenever the sender set a non-empty
    salt. There is intentionally no separate ``cache_salt`` parameter —
    duplicating the source of truth would risk silent isolation bugs
    where a caller passes ``ipc_key`` but forgets the salt.

    ``request_configs`` is likewise read from ``ipc_key`` and exposed through
    every produced key's ``extra_attributes`` field. Each key receives a
    shallow copy so modules can enrich one key without affecting another.

    Args:
        ipc_key: The IPC key providing model_name, world_size, worker_id,
            cache_salt, and request_configs.
        chunk_hashes: List of chunk hash bytes, one per chunk.
        object_group_ids: Object group ids to produce keys for.
        shard_replication_desc: How each object group is spread over the kv ranks
            (the registration's :class:`ShardReplicationDesc`;
            :data:`DEFAULT_SHARD_REPLICATION_DESC` stores every group per rank).
        chunk_size: Effective full chunk size when ``chunk_hashes``
            identify unfull chunks; adds it as an internal identity tag.

    Returns:
        list[list[ObjectKey]]: The i-th element is the list of ObjectKeys
        for ``object_group_ids[i]``.
    """
    cache_salt = ipc_key.cache_salt
    extra_attributes = (
        ipc_key.request_configs if ipc_key.request_configs is not None else {}
    )
    tags = _get_object_identity_tags(ipc_key.request_configs, chunk_size)

    return [
        [
            ObjectKey(
                chunk_hash=chunk_hash,
                model_name=ipc_key.model_name,
                kv_rank=kv_rank,
                object_group_id=object_group_id,
                cache_salt=cache_salt,
                extra_attributes=extra_attributes,
                tags=tags,
            )
            for chunk_hash in chunk_hashes
            for kv_rank in _lookup_kv_ranks(
                ipc_key,
                shard_replication_desc.tp_replicas(object_group_id),
                shard_replication_desc.dcp_shards(object_group_id),
            )
        ]
        for object_group_id in object_group_ids
    ]


def ipc_key_to_grouped_object_keys(
    ipc_key: "IPCCacheServerKey",
    chunk_hashes: list[bytes],
    object_group_ids: list[int],
    group_layout_descs: dict[int, MemoryLayoutDesc],
    attn_desc: AttnWindowDesc,
    shard_replication_desc: ShardReplicationDesc,
    chunk_size: int | None = None,
) -> list[GroupedObjectKeys]:
    """Expand an IPC key and its chunk hashes into prefetch key rows.

    Produces one :class:`GroupedObjectKeys` row per ``(object group, kv rank)``,
    group-major and rank-minor (all ranks of ``object_group_ids[0]`` first, in
    rank order, then the next group, ...). Every row is chunk-ordered over
    ``chunk_hashes``.

    Args:
        ipc_key: The IPC key providing model_name, world_size, worker_id,
            and cache_salt.
        chunk_hashes: Chunk hash bytes, one per chunk, in token order.
        object_group_ids: Object group ids to produce rows for, in the order
            the rows should appear.
        group_layout_descs: Maps each object group id to its memory layout.
        attn_desc: Registration-wide attention windows; the window of object
            group ``g`` is ``attn_desc.num_chunks_in_sw[g]``.
        shard_replication_desc: How each object group is spread over the kv ranks; a
            replicated group yields one row per token shard per
            ``tp_replicas`` ranks, with ``num_kv_readers`` the ranks sharing
            that shard.
        chunk_size: Effective full chunk size when ``chunk_hashes``
            identify unfull chunks; adds it as an internal identity tag.

    Returns:
        ``len(object_group_ids) * num_ranks`` rows, group-major / rank-minor.

    Raises:
        ValueError: If an object group id has no layout in
            ``group_layout_descs`` or no window in ``attn_desc``.

    Note:
        A key without ``worker_id`` fans out to every kv rank of its world
        size; a worker-specific key yields that rank only. ``cache_salt`` is
        taken from ``ipc_key``. Every produced key receives a shallow copy of
        ``ipc_key.request_configs`` through ``extra_attributes`` when request
        configs are present.
    """
    tags = _get_object_identity_tags(ipc_key.request_configs, chunk_size)
    extra_attributes = (
        ipc_key.request_configs if ipc_key.request_configs is not None else {}
    )
    rows: list[GroupedObjectKeys] = []
    for object_group_id in object_group_ids:
        layout_desc = group_layout_descs.get(object_group_id)
        if layout_desc is None:
            raise ValueError(
                f"ipc_key_to_grouped_object_keys: no layout for object group "
                f"{object_group_id} (have {sorted(group_layout_descs)})"
            )
        if not 0 <= object_group_id < attn_desc.num_object_groups:
            raise ValueError(
                f"ipc_key_to_grouped_object_keys: object group {object_group_id} is "
                f"outside attn_desc's {attn_desc.num_object_groups} groups"
            )
        window = attn_desc.num_chunks_in_sw[object_group_id]
        num_kv_readers = shard_replication_desc.num_kv_readers(object_group_id)
        for kv_rank in _lookup_kv_ranks(
            ipc_key,
            shard_replication_desc.tp_replicas(object_group_id),
            shard_replication_desc.dcp_shards(object_group_id),
        ):
            rows.append(
                GroupedObjectKeys(
                    keys=[
                        ObjectKey(
                            chunk_hash=chunk_hash,
                            model_name=ipc_key.model_name,
                            kv_rank=kv_rank,
                            object_group_id=object_group_id,
                            cache_salt=ipc_key.cache_salt,
                            extra_attributes=extra_attributes,
                            tags=tags,
                        )
                        for chunk_hash in chunk_hashes
                    ],
                    object_group_id=object_group_id,
                    layout_desc=layout_desc,
                    sliding_window_size=window,
                    num_kv_readers=num_kv_readers,
                )
            )
    return rows
