# ADR-004 Schema, scene, prefab, and cooked formats

**Accepted on 2026-11-24**

Replace `bevy_reflect` with `#[derive(Schema)]` for type and field metadata, schema hashes, dynamic
field access, and RON and binary codecs. A canonical `FieldPath` addresses the same field in the
inspector, prefab overrides, and property animation. Use compact `PackedU16`, `PackedU32`, `PackedI32`,
`PackedF32`, and byte payloads for bulk data.

## Authoring

- Use compact `.scene.ron` and `.prefab.ron` with a flat entity table, stable UUIDs, asset aliases,
  deterministic ordering, and default elision. Store sparse overrides by `FieldPath`.
- Derive nested prefab entity UUIDs from the instance UUID and the child UUID using UUID v5. Remap
  internal entity references and preserve external ones. Detect cycles during expansion and report
  them as diagnostics. Revert removes an override. Apply changes the prefab and clears the override
  as one editor operation.
- Resolve animation targets from the scope that authored the animation reference. A prefab reference
  searches its definition and the enclosing scopes. An added or overridden reference searches the
  mount's enclosing scopes before the mounted prefab. Direct scene references use final scene UUIDs.
  Flattened Play snapshots keep these bindings so instances can share a clip and reload its tracks.
- Preserve unknown component payloads losslessly when a project Schema is unavailable. Show them
  read-only, allow an explicit undoable removal, and round-trip them when unrelated fields change.
  This is the v2 successor to the unknown-component contract in v0 ADR 0090.
- Store portable 3D camera, light, geometry, physics, and spatial audio components with the same
  Schema and prefab overrides. Geometry and material fields may select exact auxiliary products.
  Runtime plugins resolve these references into renderer assets and collision shapes.

## Delivery

- Cook prefabs and overrides into flat `.nscn` data with an `NSCN` header, asset product keys,
  entity UUID and parent-index rows, and columns keyed by component type. Use compact binary
  payloads and contiguous packed arrays. Instantiate ECS components without an intermediate value tree.
  Derived Schema declares the native Postcard codec in the catalog. A handwritten Schema must
  declare a matching codec before it can be cooked or registered for native loading.
- NSCN version 3 stores exact 32-byte asset product keys and shared animation target scopes.
  Schema references preserve explicit product selection through RON and Postcard. Re-cook older
  scene archives to use the new dependency table.
- NPAN version 2 adds 3D vectors, four-channel vectors, quaternion rotations, and cubic Hermite
  tracks. Unit quaternions use shortest-arc interpolation on eased tracks. Cubic derivatives use
  value units per second, and cubic rotation samples are normalized. Re-cook property animation
  clips to upgrade from version 1.
- Runtime animation graphs compose NPAN clips using the same target scopes and Schema writers.
  Games construct the shared graph asset in Rust and keep parameters, clocks, and root-motion
  deltas on each instance. Marker messages and clocks advance after the pose writes succeed.
- Place cooked products in a deterministic `.npak` archive. The `NPAK` version 2 directory uses
  a source UUID followed by a product UUID. A nil product UUID selects the primary product.
  Entries use raw, LZ4, or Zstd blocks and support independent reads. Use `UUID` and `UUID.UUID`
  as the flat virtual names for primary and auxiliary products in archives and memory sources.
- Mesh, skeleton, 3D material, and model products use `NMSH`, `NSKL`, `NMAT3`, and `NMDL`.
  Product links refer to the archive's exact keys. NMDL v3 stores node UUIDs, skin palette
  bindings, morph weight overrides, cameras, and punctual lights. Camera and light attachments
  retain their node-local axes. NMSH v2 stores dense or sparse position, normal, and tangent
  deltas together with the default weights. NPAN v2 stores morph-weight animation in indexed
  scalar tracks. Export packages these products for loading through Nara's runtime codecs.
- NMAT3 v3 stores PBR and unlit shading models, clearcoat and sheen parameters, and each
  texture slot's effective UV set and affine transform. Re-cook products from older versions
  of these model, mesh, and material formats.
- Recast bakes `.nav.ron` recipes to NNAV v1. It stores little-endian XYZ vertices and triangle
  indices. Shared indexed XYZ edges connect walkable regions, and endpoint projection uses
  3D proximity to select a floor. Games load the same NNAV product through `NavMeshAsset`.
- Cook image products to NIMG v2 with an explicit mip count and tightly packed levels. PNGs
  default to RGBA8 and can opt into mip generation. Model textures use a role-appropriate
  filter and may use BC7, BC5, or BC4 when the base extent is block-aligned. A device without
  BC support expands those formats during upload. NMAT3 and NTLS preserve the sampler's
  mip selection and 1×–16× anisotropy limit. Re-cook NIMG and NTLS version 1 products.
- Cook sprite material descriptors to stable shader UUIDs and linear RGBA uniforms. Lower `.wesl`
  hooks and validate them against the same 2D material interface as `.wgsl` hooks. The `Shader`
  NPAK entry holds UTF-8 WGSL. A `.post.wesl` entry lowers to a complete WGSL module and uses the
  `PostProcessShader` entry kind. Source modules used by imports stay in the project.
- Let the game own its save snapshots separately from its cooked asset and scene formats.
- The runtime preloads scenes and their product dependencies through the asset server. A ready
  preload can activate an additive instance or replace the main scene at the scene update boundary.
  Activation rechecks the source and resident assets before committing entities.

`nara_scene::authoring` owns compact authoring validation, prefab expansion, and atomic saves.
Documents carry stable document and entity UUIDs. Component payloads use schema version one by
default, with explicit version overrides for other revisions. `nara_reflect::Schema` supplies
field metadata, typed codecs, and defaults. Projects can also construct worlds in Rust.
