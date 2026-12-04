# ADR-005 Asset identity and hot reload

**Accepted on 2026-11-24**

- Identify persistent assets with `AssetId(Uuid)`. Track a small RON `<asset>.meta` sidecar beside
  each source with the ID, importer, and settings. Generate a UUID v7 at first discovery. Move the
  asset and its sidecar together so references survive renames and moves.
- Resolve `AssetProductRef` pairs through `nara_asset` and load typed `Handle<T>` values
  asynchronously. The primary product aliases the source UUID for code that loads a single
  product. A source adapter can derive an auxiliary UUIDv5 from stable intrinsic names.
- Use upstream `notify` under the optional `hot-reload` feature. Retire `vendor/notify`. Reload changed
  source scenes, prefabs, shaders, materials, and textures in the editor and development Play session.
- Register byte importers by sidecar importer ID and use registered filename suffixes for discovery.
  An importer emits a primary product plus auxiliary products with exact product dependencies.
  Key bundle caching under `.nara/cache/` by source bytes, sidecar bytes, importer version, target,
  and the logical path for path-dependent importers. An asset-root-scoped reader records each
  companion's registered path, UUID, sidecar hash, and content hash when read. Revalidate these
  inputs before reusing the bundle. Importers with untracked inputs opt out of persistent caching.
  A temporarily unavailable optional companion keeps its bundle out of the cache until its inputs
  can be verified. Cook traverses product dependencies across sources and publishes one archive.
- Each `NIC1` cache entry stores a BLAKE3 checksum, a dependency manifest, and the complete
  import bundle. Verify the checksum before decoding or consulting companion files. Explicit
  keys must account for every input and store an empty manifest. The codec version participates in
  every key. Bump it when the bundle, manifest, or product wire formats change incompatibly.
- WESL imports resolve through the asset-root-scoped companion reader. Edits to a shader entry
  or a resolved WESL module trigger a fresh material preparation in the development game. The
  import cache observes companion contents and sidecars as well as the embedded module library.
- A development source can mount the same adapters and load the resulting products through the
  cooked runtime loaders. Its in-memory bundle cache can opt into disk sharing with host Cook.
  Verified disk hits return the original companion observations. A single-link bundle's mtime
  refreshes at most once per hour. Cache I/O stays relative to verified directory handles.
  Cook sweeps after misses. Preview coalesces successful publications and sweeps after one second
  of inactivity or when the mount closes. A busy cache defers the sweep. The default sweep reclaims
  unlocked staging files at least an hour old, drops bundles older than 30 days,
  and evicts oldest bundles to fit in 512 MiB. `ImportCache::prune` exposes the policy for tooling.
  Cook and preview keep the imported bundle when cache publication still fails after a sweep and
  retry. Archive writes report their own errors.
- The optional `ProjectImportWatchPlugin` revalidates imported manifests
  and raw product bytes read by resident loaders, including during nested dependency decodes.
  Products of one source are prepared before they replace their published values as a batch.
  Each keeps its handle, and a failed reload keeps the last usable values. The watcher releases
  observations for removed or replaced slots and when the project mount is withdrawn.
- Keep CPU image import, reload, Cook, and local artifact caching in `nara_asset`.
  `nara_render_core` owns prepared image views, upload, and GPU residency.
- The Baozi adapter preserves source-scoped identities for model nodes, named animations, and
  texture variants. Typed glTF source ordinals keep auxiliary keys stable when scene selection
  remaps the node, mesh, skin, animation, material, or image tables. A model image shared by
  several slots may emit separate role-specific
  products under the same source. Material references select those exact product keys, so a
  change in compression support on the device only changes the upload representation.
