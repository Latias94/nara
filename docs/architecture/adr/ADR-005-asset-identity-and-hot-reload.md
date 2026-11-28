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
- Register byte importers by sidecar importer ID. An importer emits a primary product plus
  auxiliary products, each with an exact product dependency list. Key single-file bundle caching
  under `.nara/cache/` by source bytes, sidecar bytes, importer version, and target platform.
  Importers that read external source files opt out of bundle caching. Cook traverses product
  dependencies across sources and publishes one archive.
- A development source can mount the same adapters and load the resulting products through the
  cooked runtime loaders. A reload stages an individual product before replacing its published
  value and retains its existing handle.
- Keep CPU image import, reload, Cook, and local artifact caching in `nara_asset`.
  `nara_render_core` owns prepared image views, upload, and GPU residency.
