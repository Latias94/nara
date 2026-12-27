# ADR-013: Nested Prefabs, Sparse Overrides, and Budgeted World Streaming

- **Status**: Accepted
- **Date**: 2026-12-27

## Context & Decision Drivers

Multi-chapter worlds and RPG/strategy scenes require deep prefab inheritance and composition
without fragile index drift, single-Undo multi-document Apply across Variant and Instance chains,
and frame-budgeted async chunk streaming whose saved state restores cleanly with zero frames of
pop-in or entity loss across chunk unload/reload and save/load cycles.

## Decision Outcome

### Unambiguous `KeyedList` Addressing and `KeyedListPatch` (`nara_reflect`)

- `ComponentPropertyKey` implements `Hash` and formats unambiguously inside
  `ComponentFieldPathSegment::Key` as `[key="..."]` (`String`), `[key=42i]` (`I64`), and
  `[key=42u]` (`U64`), preventing signed/unsigned collisions while preserving `v1` `[0]`,
  `["quoted"]`, and `#Variant` text, Postcard (tail-appended tag `3`), and fingerprint bytes.
- `ComponentValue::{resolve_path_with_schema, canonicalize_path_with_schema, read_path_with_schema,
  set_path_with_schema}` provide the single schema-aware path SSOT; schema-free path traversal
  rejects `Key` segments with `KeyRequiresSchema`, while schema declaration paths retain `ListItem`.
- `KeyedListPatch` (`remove -> insert -> reorder -> patch`, bounded by `MAX_KEYED_LIST_PATCH_OPS`)
  validates conflict rules atomically on a working clone before mutating (rejecting remove+patch,
  remove+reorder, duplicate inserts/reorders, self/deleted anchors, and key-member mutations).

### Unified Nested Prefab Graph, Sparse Baselines, and Provenance (`nara_scene_data`, `nara_cook`)

- `PrefabVariant` (`PrefabEdgeKind::Variant`) and `PrefabInstance` (`PrefabEdgeKind::Mount`) share
  one active edge stack for mixed-edge cycle detection and a scoped `PrefabResolverCache` that
  checks active edges before lookup and re-registers all transitive `AssetId` dependencies on hit
  so Cook's NIC1 fingerprint never misses deep edits.
- Both `PrefabInstance` and `PrefabVariant` support multi-level `child:<u1>/<u2>/...` override
  paths (Variant edges consume zero `child:` segments; ordinary parent/child rows consume zero
  mount segments), sparse optional `override_baselines` (`OverrideBaseline`), and
  `keyed_list_patches` (`RawKeyedListPatch`), lowered into flat cooked `NSCN`/`NPRF v1` with zero
  shipping patch cost.
- 3-way reconciliation compares `override_baselines` against old/new base values, emits explicit
  `UnknownBase` when a baseline is absent or uninterpretable (never substituting the current base),
  auto-merges disjoint per-key `KeyedList` edits without index drift, and advances baselines /
  prunes `RedundantWithNewBase` atomically only after full validation.
- `ExpandedScene` interns ancestor chains into `PrefabProvenanceTable` (`PrefabChainId`), while
  field-level `ComponentProvenance` is opt-in via `ExpandOptions::with_field_provenance(true)`
  (disabled by default in Cook for zero extra allocations).

### Extended `ScenePatch` and N-Document `PairedTransaction` (`nara_editor_core`, `nara_dev_protocol`, `nara_project`)

- `ScenePatch` covers `SceneDocument.variant` (`base_prefab`, `added_children`, `removed_children`,
  `overrides`, `override_baselines`, `keyed_list_patches`) so variant-only edits participate fully
  in history, dirty state, undo/redo, rebase, and alias rebinding.
- N-document `PairedTransaction` generalizes 2-tab history pairing across arbitrary Scene/Variant/
  Prefab Apply chains (`PrefabLayerTarget::{Immediate, Asset, RootBase}`), preflighting every
  participant on insert, truncation, eviction, close, reload, and replay, simulating on clones
  before publish, and computing full working+saved consumer DAG save obligations with unified CAS
  preflight.
- `AuthoringSpatialSnapshot` carries compact interned `prefab_chains` and per-entity
  `prefab_chain_id` / `override_count`, paired with bounded `QueryPrefabProvenance` over IPC/MCP.

### Off-World Budgeted `PreparedScene` Streaming and Durable Migration (`nara_scene`, `nara_nav`)

- Heavy column decoding, row suppression (`Despawned` / outbound-`Migrated` + descendant subtrees
  with dense slot remapping), validation, and origin-offset tracking execute **off-world** inside
  owned `PreparedScene<'static>` under a global `SceneWorkBudget` shared across all pending
  requests (`deterministic` mode advances strictly by sorted work units; wall-clock budgets apply
  only when non-deterministic). Mid-prepare cancellation drops pure Rust state with zero ECS
  entities, zero observer triggers, and zero `SpatialPropagate`/`OriginRebase` residue.
- World partition state, ledgers, and retirement guards key by immutable 3D `RegionId { scene,
  x, y, z }` and instance generation, separating immutable `PersistentPlacementId { home_region,
  entity }`, current persistent ownership (`Region(RegionId)` vs `PersistentWorld`), durable
  inbound records (`MigratedInboundRecord`), and orthogonal `Mutated` state.
- Atomic publish spawns surviving authored rows + inbound migrated entities and executes registered
  fallible `PartitionEntityStateApplier`s with ledger revision CAS strictly **before** emitting
  `Ready` (zero frames of pop-in). Unload detaches active indexes, emits `Retiring`, and despawns
  entities across bounded `max_retire_entities_per_step` batches before emitting `Unloaded`.
- `SceneManager::migrate_entity_ownership` preflights the full descendant subtree, preserves world
  TRS across non-identity parents and `OriginRebase`, acquires destination asset leases before
  transferring ownership/indexes/ledgers, and rejects `Retiring` targets.
- `PartitionLedgerSnapshot` derives `Schema` cleanly for `NSAV v1` save embedding without adding a
  `nara_scene -> nara_save` dependency edge. `nara_scene` exposes lightweight lifecycle/gate types
  unconditionally while `nara_nav` exposes `PartitionNav2dBridgePlugin` and
  `PartitionNav3dBridgePlugin` behind dependency-free `scene-runtime`, honoring `(RegionId,
  instance, generation)` `SceneActivationGate` prepare/ack/commit/abort under both `PostUpdate`
  and `App::step_fixed`.

## Consequences & Trade-offs

- Off-world `PreparedScene<'static>` eliminates Bevy `DefaultQueryFilters` / `query_including_disabled`
  observability leaks and cancellation cleanup bugs at the cost of holding decoded column storage
  in memory during `Preparing`.
- Requiring explicit signed/unsigned integer key suffixes (`42i`/`42u`) trades minor verbosity for
  lossless schema-independent path round-trips.

## Considered Options

- **In-World `StagedSceneEntity` disabling marker during multi-frame spawn**. Rejected because
  `SpatialPropagate` (`query_including_disabled`), `OriginRebase`, `SceneMemberIndex` hooks, and
  `Changed` detection still observe or miss half-staged entities.
- **Tombstone-only migration records in the home region**. Rejected because unloading the target
  region or saving while unloaded permanently loses migrated entities on reload.
- **Direct `nara_scene -> nara_save` dependency**. Rejected under ADR-001; `PartitionLedgerSnapshot`
  exposes a pure `Schema` DTO verified through root integration tests.
