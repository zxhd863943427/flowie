# Changelog

## [Unreleased]

### Changed

- `Engine::on_fetched` and `Engine::on_saved` merge every record of a batch first (a record that comes twice merges with its first version) and hand them to `RecordStore::apply` in one call, followed by their bases, so stores that derive a view from their records derive it once per batch.

## [0.1.0] - 2026-12-07

### Added

- `treeloom::hlc`: `Hlc` (48-bit wall ms, 16-bit counter, 64-bit actor) with 16-byte big-endian binary and `wall12-counter4-actor16` wire encodings, monotonic `HlcClock`, compact per-field `Clocks<const N: usize>`, and `REMOVED`.
- `treeloom::topology`: generic movable-tree CRDT settlement (`TopologyNode`, `RecordMap`, `PurgedSet`, `view_parent`, `undo_cycles`, `find_cycle`, `closes_cycle`, `revivals`, `sort_siblings`, `trashed`, `trashed_subtree`, `TopologyIndex`, `TreeRecord`, and `MovableTree`) parameterized over `BuildHasher`.
- `treeloom::merge`: `Reg<T>`, `Position<Id>`, `merge_reg`, `later`, `merge_reg_map`, `merge_extra`, and 3-way conflict helper `lost_reg` with deterministic JSON tie-breaking.
- `treeloom::wire`: `VERSION`, `WireEnvelope`, `Envelope<K>`, `SaveResult<E>`, `ChangeBatch<E>`, `ModifyRequest<E>`, and `ModifyResponse<E>`.
- `treeloom::engine` & `treeloom::memory`: IO-free base-aware `Engine`, `RecordStore`, `Backend`, `SyncRecord`, `EnvelopeCodec`, `JsonRecordCodec`, `SyncReport`, `sync_once`, and `MemoryServer`.
