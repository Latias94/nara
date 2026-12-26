# ADR-005: UUID Asset Identity, Import Caching, Overrides, and Hot Reload

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

Files move, model exporters reorder tables, and external tools can edit assets while the editor
is open. Cook and preview need stable references, validated dependency reuse, and a way to keep
the last usable scene when an edit is incomplete or invalid.

## Decision Outcome

### Identity and importer ownership

- Identify persistent assets with `nara_core::AssetId(Uuid)`. First discovery generates a UUIDv7
  and records it in `id` alongside the importer ID and settings in a RON `<asset>.meta`
  sidecar. Move the source and sidecar together. One canonical table
  (`crates/nara_asset_core/src/classification.rs`) governs discovery, `ImporterRegistry` lookups,
  direct-source kinds, and Cook raw-authoring guards: longest dot-delimited suffix wins (ignoring
  ASCII case), explicit registrations win ties, unclaimed `.po` and `.csv` report diagnostics without
  blocking sidecar generation for other resolvable assets, and bare `.wesl`/`.wgsl` resolve as
  `nara.shader-lib` companions with ambiguity rejection and exact display-name tracking.
  Existing sidecars retain their IDs and declared importers.
- `nara_core::source::AssetProductRef` pairs an `AssetId` with an `ImportedProductId`. The primary
  uses the source UUID. Derive auxiliary UUIDv5 keys from stable intrinsic names or source ordinals. `nara_asset`
  maps persistent `AssetProductRef` keys onto runtime slots identified by `AssetHandleId(u64)`.
  `Handle<T>::id()` returns that runtime ID. Importers emit a primary, auxiliary products, and
  exact product dependencies. Cook traverses dependencies across sources.
- Delivery supports async segmented loading over `NPAK v1`. Cook emits
  `.nara/derived/cook/assets.manifest` (`NMAN` v1), a small boot `NPAK v1` (fonts, boot UI, initial
  scene closure), and on-demand segment `NPAK v1` packs under `.nara/derived/cook/packs/`. `RuntimeAssetBackend` provides
  deterministic `read_resident` (returning `NotResident` on uncached remote reads) and cancellable
  async `request` with plain HTTP `GET` streaming as the mandatory baseline (optional `206` Range
  under the same contract) bounded by explicit JS, WASM decode, output, and GPU staging budgets.
  Desktop and headless builds retain synchronous deterministic parity.
- Admit `.glb`, `.gltf`, `.vrm`, `.obj`, `.ply`, and `.stl` through `nara.baozi`. Repair a misregistered
  sidecar while preserving its UUID. Baozi's typed glTF ordinals preserve source-scoped keys across
  selected-scene remaps of nodes, meshes, skins, animations, materials, and images. A shared image
  can yield separate role-specific products. A device's compression capabilities change the upload
  representation while material references keep selecting the same product keys.
- `BaoziImportSettings` in `.meta` remaps source slots through `material_overrides` and
  `texture_overrides` to exact product references, preserving source bytes and UUID derivation.
  `nara_import_baozi::import_with_report` returns structured `ModelImportWarning` entries.
  See the [integration notes](../baozi-and-fret-integration.md) for key selection and format rules.

### Dependency-tracked `NIC1` cache

- Key `.nara/derived/import-cache/` bundles (L1, plus optional OS-level L2 Shared DDC under
  [ADR-012](ADR-012-workspace-layout-and-caches.md)) by source bytes, sidecar bytes, importer
  version, delivery target, cache codec and cooked product format versions, and logical path when
  path-dependent. A
  root-scoped reader records companion paths, UUIDs, sidecar hashes, content lengths and hashes,
  and stem lookups with their candidate extensions and unique matches. Revalidate both file
  fingerprints and stem uniqueness before reuse. Importers with untracked inputs or unavailable
  optional companions bypass disk caching. WESL imports use that reader, and the embedded module
  library also feeds the cache key.
- A `NIC1` entry stores the `NIC1` magic and a 32-byte BLAKE3 checksum, followed by the
  dependency manifest and complete bundle payload. The manifest stores file fingerprints in
  path order, then stem resolutions ordered by scoped stem and extension set. Compute the checksum
  over the domain `nara.import-cache.bundle.v1\0` (including the trailing NUL), the 32-byte cache key,
  and the manifest plus bundle payload bytes (`crates/nara_asset_authoring/src/cook/cache.rs`). Verify the
  checksum before decoding or consulting companions. Bump `nara.import-cache.codec.v1` in keys
  for cache codec changes and `nara.cooked-products.v1` for incompatible cooked product changes.
  Explicit keys account for every input and store an empty manifest.
- The bundle starts with a little-endian `u32` product count, then the primary and subproducts.
  Each record holds a 32-byte reference, `u64` kind, `u32` dependency count, and a `u32` length
  with `ProductCompression` in its top two bits, followed by dependency keys and product bytes.
- Use verified directory handles and handle-relative I/O to avoid path check/use races. `File`
  locks coordinate readers, atomic staging publication, and pruning. Reimport and replace corrupt
  entries. Cook and preview keep the imported bundle if disk publication fails after sweep and
  retry, including on full disks. Archive writes still report their own errors.
- A preview mount can opt into disk sharing with host Cook while retaining its in-memory cache.
  Verified hits return the original companion observations. Only single-link bundle files qualify
  for mtime refresh, at most once per hour by default. Cook sweeps after misses. Preview coalesces
  publications and sweeps after one second idle or when the mount closes. Busy caches defer pruning.
  `ImportCache::prune` reclaims unlocked staging at least one hour old, expires bundles past 30 days,
  and evicts the oldest bundles to fit in 512 MiB by default.

### Reload and external edits

- Optional `hot-reload` uses upstream `notify` for source scenes, prefabs, shaders, materials, and
  textures in editor and development Play. Edits to a WESL entry or its resolved modules prepare
  fresh materials. `ProjectImportWatchPlugin` revalidates manifests and raw bytes observed by
  resident loaders, including nested decodes. Catalogue changes refresh the registered source
  index before revalidation. Prepare all products from a changed source before
  publishing the batch. Keep handles and last usable values on failure. Release observations when
  slots are removed or replaced or the project mount closes.
- `nara_asset_authoring` owns image import and caching. `nara_asset` coordinates reload. `nara_render_core` owns prepared
  image views, upload, and GPU residency. Source-backed preview uses the cooked runtime loaders.
- `EditorDocument` computes `baseline_hash` from the same raw bytes it reads for decoding.
  `EditorSession` checks the current raw-byte digest before replacing a saved document and advances
  its baseline after a successful save or accepted reload. Preserve dirty edits and surface a
  conflict when an external edit changes the saved bytes.

## Consequences & Trade-offs

- Sidecars and deterministic subproduct keys let moves, reimports, and overrides preserve
  references. Cache correctness depends on tracking every import input.
- Best-effort cache writes keep Cook usable under storage pressure. Reload batches and document
  conflict checks preserve the last usable state while invalid or concurrent edits are resolved.

## Considered Options

- **UUID sidecars, verified bundles, and atomic publication**. Accepted for stable references
  and bounded, recoverable reimports.
- **Unity-style mutable `.meta` `fileIDToRecycleName` ledgers**. Rejected because stateless UUIDv5
  derivation and explicit slot overrides avoid history-dependent IDs and ledger merges.
- **Silent overwrite of external edits**. Rejected because AI and text editors share the same
  documents. The byte baseline detects changes even when a save changes only formatting.
