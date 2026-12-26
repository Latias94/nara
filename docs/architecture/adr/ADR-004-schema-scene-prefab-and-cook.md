# ADR-004: Schema Reflection, Deterministic Authoring, Cooked Formats, and Saves

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

Rust code, text editors, and the visual editor need one set of field and reference semantics.
Shipping games need directly loadable data. Player saves need an independent schema and storage
lifecycle across desktop and browser targets.

## Decision Outcome

### Schema and authored documents

- `nara_reflect::Schema` (`#[derive(Schema)]`) and unsealed non-ECS `SchemaValue`
  (`#[derive(SchemaValue)]`) supply type and field metadata, defaults, dynamic access, and typed
  RON and binary codecs. `ComponentValueShape` supports first-class `Enum` (explicit `u16` wire
  discriminants), `Set` (`SetPatch`), and `Bitmask` (`BitmaskPatch`). `postcard_schema_hash()`
  (`nara.postcard-schema.v1`) hashes wire layout, defaults, and validation constraints. Read aliases,
  presentation metadata, and edit permissions are excluded. Native and dynamic Postcard encoders
  and typed decoders reserve collection elements against a default 65,536-element budget per
  untrusted payload, with explicit `PostcardLimits` (`*_with_limits`) opt-in for trusted large
  local saves.
  `ComponentSchema` and `ComponentFieldSchema` carry optional
  `attributes: BTreeMap<String, ComponentValue>` through `#[schema(attr(...))]`. Empty attributes
  are elided. Use `PackedU16`, `PackedU32`, `PackedI32`, `PackedF32`, and byte payloads for bulk
  values. `Schema` supports plain types. ECS registration requires both `Component` and `Schema`.
- Canonical `FieldPath` (including `#Variant` segments and root list indices) addresses the same
  data in the Inspector, prefab overrides, and property animation. Heterogeneous
  `ComponentValueShape::DynamicMap` recursively visits `AssetRef` leaves for Cook dependencies and
  `EntityRef` leaves for prefab remapping.
- `nara_scene::authoring` validates and atomically saves compact `.scene.ron` and `.prefab.ron` v1.
  Store a flat entity table, stable document and entity UUIDs, asset aliases, deterministic order,
  elided defaults, and sparse overrides by `FieldPath`. Component schemas default to version 1 and
  record other versions explicitly. Unknown payloads round-trip losslessly, appear read-only,
  and support explicit undoable removal. Projects can also construct worlds directly in Rust.
- Derive each nested prefab entity UUIDv5 from the instance and child UUIDs. Remap internal
  references, preserve external references, and diagnose expansion cycles. Revert removes an
  override. Apply edits the prefab and clears the override in one editor operation.
- Animation references resolve from their authoring scope. Prefab references search the definition
  and enclosing scopes. Added or overridden references search the mount's enclosing scopes first.
  Direct scene references use final UUIDs. Flattened Play snapshots preserve the bindings so
  instances can share clips and reload tracks.
- Author camera, light, geometry, physics, and spatial audio with the same Schema and override
  rules. Geometry and material fields can select exact auxiliary products. Runtime plugins hydrate
  the references into renderer assets and collision shapes.

### Cooked formats

Cook writes deterministic NPAK v1 archives. The little-endian 26-byte header holds `NPAK`, version
`u16`, entry count `u32`, TOC offset `u64`, and TOC length `u64`. The data region is followed by
68-byte TOC rows in key order. Each row stores a 32-byte key, `u64` kind, offset, stored length,
and decoded length, followed by `u32` compression. UUID bytes use network order, source first.
A nil product UUID selects the primary. Archives and memory sources use flat `UUID` and `UUID.UUID`
virtual names. Entries support independent raw (0), LZ4 (1), or Zstd (2) reads, up to 262,144
entries and 256 MiB per decoded entry. Stored LZ4 blocks are capped at 15 MiB.
After the rows the TOC always includes `path_count: u32`, even when zero. Each path stores a u32
primary row index, u16 length and UTF-8 bytes in strict path order. The TOC ends at EOF.

An optional `DistributionRootV1` (`NDR1`) binds a manifest digest and parent build ID outside NMAN
and NPAK. Reject unknown required features or sections and bounds-check skipped optional rows.
Read patches by descending priority. Overlay inherits missing products, FullSnapshot ends lookup,
and a tombstone hides the exact product and its primary path from lower layers.
See the [wire format index](../wire-formats.md) for section IDs, limits and compatibility rules.

`NpakEntryKind::Custom(u64)` reserves bit 63 for extensions. Derive the tag from the first eight
BLAKE3 bytes of a portable dot-separated name, read little-endian, with bit 63 set. Built-in tags
`1..=34` are deliverable (`Raw` tag `5` enforces general archive bounds; typed tags run
format-specific validators), and decoders reject `0` and `35..(1 << 63)`. Tags `20..=34` identify
`NPRF`, `NAGR`, `Shader3d`, `NLOC`, `NTBL`, `NTML`, `NMS2`, `NAMX`, `NTER`, `NavMesh2d`, `PCLIP`,
`PDB0`, `NCHR`, `NDLG`, and `NQST`, respectively. `ProductCompression` carries the feature-independent
import hint `Auto` (0), `None` (1), `Lz4` (2), or `Zstd` (3) through `NIC1` and Cook. Archive rows
store the codec actually used.

| v1 payload | Contract |
| --- | --- |
| `NSCN` | Flat `.nscn` scene with 32-byte product keys, entity UUID and parent-index rows, component-type columns, packed arrays, and shared animation target scopes. |
| `NMDL` | Node UUIDs, exact product links, skin palette bindings, node morph weights, cameras, and punctual lights with node-local axes; node transforms enforce the same finite shear-free TRS validity at Cook/decode and runtime instantiation. |
| `NMSH`, `NSKL` | Mesh and skeleton. Meshes store dense or sparse position, normal, and tangent deltas with default morph weights. |
| `NMAT` | PBR and unlit shading, clearcoat, sheen, and each texture slot's effective UV set and affine transform. |
| `NIMG`, `NTLS` | Image (`Rgba8`/BC/ETC2/ASTC + linear `Rgba16Float` tag 15) and tileset (optional companion normal/specular/mask maps via header byte 11 bit 7). Preserves mip counts and `1×..=16×` anisotropy. |
| `NDLG`, `NQST` | Pure-data dialogue graphs (`Dialogue`, tag 33) and quest catalogs (`Quest`, tag 34) with deterministic bounded stepping, `NSAV`-compatible snapshots, and rollback-safe runtime state. |
| `NPAN`, `NSAN`, `NAUD` | Property animation, sprite animation, and cooked audio. |
| `NNAV` | Bakes `.nav2d.ron` to XY vertices and `.nav3d.ron` to XYZ vertices with indexed triangles and shared-edge walkable portals. NPAK v1 uses `NavMesh2d` (tag 29) and `NavMesh3d` (tag 19). |
| `NUID`, `NUIA` | The cooked UI document (`NUID`) and cooked UI atlas (`NUIA`) carry typed resource links. |

- NSCN loads typed components directly into ECS. Derived Schema declares the native Postcard
  codec in the catalog. Handwritten Schema supplies a matching codec before Cook or native
  loading. RON and Postcard preserve explicit product selection.
- NPAN stores 3D and four-channel vectors, quaternion rotations, cubic Hermite tracks, and indexed
  scalar morph weights. Eased unit quaternions use shortest-arc interpolation. Cubic derivatives
  are in value units per second and cubic rotations are normalized. Runtime animation graphs
  compose shared clips with the same target scopes and Schema writers. Instances hold parameters,
  clocks, and root-motion deltas. Clocks and marker messages advance after successful pose writes.
- PNG imports default to RGBA8 and can opt into mip generation. Model textures use role-specific
  filters and may use BC7, BC5, or BC4 for block-aligned base extents. Devices without BC support
  expand the cooked textures during upload.
- Sprite material descriptors (`.mat2d.ron`) hold stable shader UUIDs and linear RGBA uniforms.
  Cook validates `.2d.wesl` and `.2d.wgsl` hooks against the same 2D interface. `Shader2d` entries
  hold UTF-8 WGSL. Both `.post.wesl` and `.post.wgsl` produce complete WGSL `PostProcessShader`
  entries. Bare `.wesl` and `.wgsl` are library modules and do not produce standalone entries.
- The asset server preloads scene products and their dependencies. At the scene update boundary,
  activation rechecks the source and resident assets before committing an additive instance or
  replacing the main scene.

### Player saves

`nara_save` owns `NSAV` v1 independently of scene and asset codecs. The facade exposes its API as
`nara::save`. `SaveStore` validates a 64-byte header with the schema version and hash, zero format
flags, payload length, and BLAKE3 digest under `SaveLimits` (default 64 MiB payload excluding the
64-byte header and 2,097,152 collection elements, configurable up to 512 MiB / 16,777,216 hard
caps; tightening limits never silently overwrites a newer valid revision). The game defines its
save Schema and an optional `migrate` hook for older versions. For a same-version change, register
the exact historical Postcard hash through `SaveStore::register_same_version_migration` or supply
the matching old type to a typed migration. Other hash mismatches fail. Unknown NSAV flags and
future versions are unsupported and never select a stale backup. Commit explicitly at gameplay
checkpoints before browser exit events (`unload` / `pagehide`).

`SaveBackend` exposes explicit-commit async `load_slot` and `commit(key, expected_revision,
operation_id, mutation)` returning typed receipts (`Conflict`, `Aborted`, quota, permission,
`Indeterminate`). Native storage atomically replaces a primary/backup container in
`{hash}.slot.nsav` under the `{hash}.slot.lock` cross-process lock. The hash comes from the slot
key, a portable name using only ASCII letters, digits, `_`, and `-`. Headless tests use
`MemorySaveBackend`. Browsers use `IndexedDbSaveBackend`
(`Uint8Array`, stable project-UUID keyspace preventing shared-origin collisions, single short
`readwrite` transaction with CAS `(incarnation, revision)` and `durability: "strict"` confirmed
strictly on `oncomplete`, plus explicit capability reporting and NSAV export/import for ephemeral
WebKit iframes).

## Consequences & Trade-offs

- Deterministic authoring supplies readable diffs and one reference model. Cook performs expansion,
  dependency traversal, and encoding before runtime loading.
- Versioned formats and explicit-commit save receipts make compatibility, quota, and multi-tab
  conflicts observable instead of silent.

## Considered Options

- **Purpose-built Schema, cooked products, and async explicit-commit saves**. Accepted for typed
  runtime loading, one authoring model, and reliable multi-megabyte saves across desktop and browsers.
- **`bevy_reflect` in the runtime**. Rejected because Nara needs a narrower stable metadata and codec
  contract and can avoid a second reflection dependency.
- **Synchronous `localStorage` or OPFS as the browser save API**. Rejected because multi-megabyte hex
  overflows `localStorage` quotas, sync traits cannot honestly wrap IndexedDB, and OPFS introduces
  exclusive-lock and iframe compatibility hazards without solving transactional primary/backup CAS.
