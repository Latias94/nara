# Nara wire formats

Internal wire formats, session protocols, and authoring snapshots were consolidated at v1 before
the first v0.1.0 release. After v0.1.0, incompatible changes require a new version or format kind.

Fixed-width scalars use little-endian order unless the
codec specifies otherwise. UUIDs use network byte order. A product key is a source UUID followed
by a product UUID (32 bytes total). A nil product UUID selects the primary product.
A digest detects changed bytes. Publisher and peer authentication require a separate trust policy.

## Permanent identities and migrated data

Preserve source UUIDs in `.meta` across moves and preserve the stable names used to derive auxiliary
product IDs. Never persist runtime slot handles. Migrate authored `nara.toml`, versioned RON scenes,
prefabs and component data explicitly. Preserve unknown component payloads through editing.
See [ADR-004](adr/ADR-004-schema-scene-prefab-and-cook.md) and [ADR-005](adr/ADR-005-asset-identity-and-hot-reload.md).

| Format | Owner and compatibility contract |
| --- | --- |
| `NSAV` | `nara_save/wire`. The 64-byte header holds magic, format version u16, schema version u16, flags u32, payload length u32, Postcard schema hash prefix (16 bytes) and BLAKE3 (32 bytes) over the first 32 bytes plus the exact Postcard payload. |
| `NSAC` | `nara_save/record`. A 32-byte prefix carries version, tombstone, receipt count, incarnation, revision and two lengths. Up to 16 receipts of 25 bytes precede a 32-byte metadata digest and independently verified primary and backup copies. Commit against the observed revision. |

Increment the game schema version when layout, defaults or constraints change. NSAV narrows
Schema's u32 to 1 through 65,535 and rejects values outside that range. For an already shipped
same-version change, register the exact historical type with `SaveStore::register_same_version_migration`.
Ordinary loads match the target type and source version/hash. Unregistered mismatches fail with
`SchemaHashMismatch`. Typed migration commits verify the original bytes and retain them as backup.
Raw version hooks handle older versions only. Unknown NSAV versions, nonzero flags, unsupported
containers and exceeded budgets block recovery. Only missing or damaged copies permit backup selection.

## Delivery and patches

| Format | Owner and layout |
| --- | --- |
| `NMAN` | `nara_asset/cooked/manifest`. A 48-byte header holds magic, u32 version, build ID and two u32 counts. Segment descriptors contain length, digest, product count and dependency IDs. Sorted 44-byte product rows map keys to segment and kind. Build ID hashes the file excluding bytes 8 through 39. |
| `NPAK` | `nara_asset/cooked`. The 26-byte header holds magic, u16 version, u32 count and u64 TOC offset and length. Contiguous payloads precede sorted 68-byte rows (key, u64 kind, offset, stored and decoded sizes, u32 codec). Raw, LZ4 and Zstd are independent per entry. The mandatory u32 path count, even zero, precedes sorted (u32 primary row, u16 length, UTF-8 path) entries. TOC ends at EOF. |
| `NBP1` | `nara_scene/cooked/boot`. Entry scene key (all zero for assets only) followed by boot product keys to EOF. |
| `NDR1` | `nara_asset/cooked/distribution`. Optional outer `DistributionRootV1`. It leaves NMAN and NPAK unchanged. |

The NDR1 writer emits this 104-byte header and 24-byte directory rows. Offsets are absolute.

| Offset | Fields in order |
| --- | --- |
| 0 | `NDR1`, major u16 (1), minor u16 (0), header length u32 |
| 12 | Required and optional feature masks, each u64 |
| 28 | BLAKE3 of the entire NMAN, then parent NMAN build ID, each 32 bytes |
| 92 | Section count u32, section table offset u64 |
| Table | One row per distinct kind with kind u32, flags u32, offset u64 and length u64 |

Readers accept newer minor revisions under the same major. Limit the root to 16 MiB and 256 rows.
Check header, table, arithmetic, bounds and disjoint payload ranges after the table, including skipped
rows. No required feature bits are defined. Reject unknown required bits, unsupported required sections
(flag bit 0) and unsupported flags on required rows. Ignore unknown optional bits and skip optional
payloads by length. Re-encoding drops skipped data. Preserve original bytes for external verification.

Kinds 1 TargetProfile, 2 Signature, 3 KeyReference, 6 ProductGroups, 7 SegmentEncryption and
8 ContentRequirements are reserved. A base has a zero parent and no patch sections. A patch must
match the base build ID and carry required kind 4 PatchPolicy (i32 priority and u8 mode). Optional
presence of kind 5 Tombstones requires the required flag and strictly increasing 32-byte keys
(up to 262,144). Verify the manifest digest and source before mounting. Search descending priority,
latest mount first on ties. A tombstone stops lookup for that exact key, including primary path lookup.
Mode 0 FullSnapshot ends the search. Mode 1 Overlay inherits only absent products.

## Cooked products

Recook from authored sources for incompatible changes. Fixed layouts require a new version or kind
for incompatible additions. Most products use a four-byte magic and u16 version. A container's
256 MiB decoded entry ceiling applies in addition to the owning codec's limits.

| Magic | Owner | Contents |
| --- | --- | --- |
| `NSCN` | nara_scene | Scene entity UUIDs, parent indices, schema-set hash, typed component columns and asset links |
| `NPRF` | nara_scene | Prefab root, slots, parent and namespace links, schema hash and columns |
| `NIMG` | nara_asset | Format, color space, flags, dimensions and independently encoded mip ranges |
| `NMDL` | nara_asset | Model node hierarchy, transforms, product links, morphs, lights and cameras |
| `NMAT` | nara_asset | Material factors, shading modes and ordered texture bindings with UV and sampler data |
| `NMSH` | nara_asset | Mesh stream mask, topology, index width, submeshes and morph deltas |
| `NSKL` | nara_asset | Joint names, parents, rest and inverse bind transforms |
| `NMS2` | nara_render_data | 2D vertices, indices and optional skin data |
| `NTLS` | nara_asset | Tileset sampler, image UUID, grid, tiles, optional animation sequences and terrain rules |
| `NTER` | nara_asset | Heightfield dimensions, scale, samples and optional splat map |
| `NSAN` | nara_sprite_anim | Version 1. Each UV frame stores a duration, marker and layout flag (0 absent, 1 followed by canvas, trim, optional pivot and sorted sockets) |
| `NSMT` | nara_render_data | v1 shader UUID, alpha mode, sorted typed parameters and image slots, stock/interface/three program digests and declaration fingerprint |
| `NS2S` | nara_render_2d | Build-only combat preset envelope, never an NPAK shader product |
| `NPPS` | nara_render_frame | Pre-reflected fullscreen post-process shader (WGSL, vertex/scene flags, uniform layout, digest) |
| `NM3S` | nara_pbr_shader | v1 (u32), shader ABI, hooks, parameters, bindings, source and digest |
| `NCVX` | nara_asset | Custom convex hull product with bounded vertex and index lists |
| `NUID` | nara_asset | UI document with embedded Fret binary, files and typed product links |
| `NUIA` | nara_asset | UI atlas pages, sprite UVs and optional nine-slice data |
| `NPAN` | nara_animation | Property tracks, keys and markers in u64 nanoseconds |
| `NAGR` | nara_animation | Animation graph parameters, clip references, nodes and transitions |
| `NTML` | nara_animation | Timeline tracks and keys in f32 seconds |
| `NNAV` | nara_nav | u32 version and dimension, vertices, triangles and links |
| `NAUD` | nara_audio | Audio codec, sample rate, channels, frame count and encoded bytes |
| `NAMX` | nara_audio | Master gain, limiter, buses, effects, sends and snapshots |
| `NLOC` | nara_content | Locale, fallbacks and text or plural entries |
| `NTBL` | nara_content | Table ID, schema digest, columns, typed cells and indices |
| `NDLG` | nara_narrative | v1 (NPAK tag 33), bounded dialogue graph ID, entry node and sorted stable-ID nodes (lines, choices, branches, mutations, commands, jumps, end) |
| `NQST` | nara_narrative | v1 (NPAK tag 34), bounded quest catalog ID and sorted acyclic quest definitions with stages, objectives, conditions, mutations and reward commands |

Fret and `Shader2d` products use UTF-8 WGSL. Post-process shaders use `NPPS`. Fonts retain their own format. Raw and custom products use
their owner's codecs. NPAK kind tags and payload magics are separate namespaces.

## Rebuildable caches and private journals

| Format | Owner and lifecycle |
| --- | --- |
| `NIC1` | nara_asset import cache. BLAKE3 binds the cache key, dependency manifest and product bundle. Reimport on mismatch. |
| `NPLC` | nara_render_core GPU pipeline cache. u32 version, device identity, length, digest and opaque driver bytes. Discard incompatible entries. |
| `NPSO` | nara_pbr_shader pipeline manifest. u32 version, variant rows and trailing BLAKE3. Regenerate from shader and pipeline inputs. |
| `NBL1` | nara_bake_lighting recovery journal for three previous outputs (103 bytes). Recover pending publication before cleanup. |
| `NCP1` | nara_cook publication journal for five previous and next file digests (329 bytes). Recover as a unit. |

## Session protocols

| Format | Owner and framing |
| --- | --- |
| `nara.net.v1` | nara_net domain, u16 version, BLAKE3-128 over one bounded Postcard packet, then the packet. |
| `NRBK` | nara_net rollback Postcard message with magic, version, session, seat and tick data, inputs, acknowledgments and optional confirmed checksum. |
| `NDC1` | nara_dev_protocol local development handshake followed by length-prefixed frames with sequence, flags, topic and up to 4 MiB of payload. |

[Runtime batch v1 and live bridge v1](adr/ADR-009-modular-plugins-and-runtime-seams.md#runtime-batch-v1-and-live-bridge-v1)
pack local `nara.Transform` as ten-float TRS rows or two-float XY rows. XY requires separate
`translation.x` and `translation.y` grants and preserves Z, rotation and scale.
Live v1 appends `translation_origin` (an optional triple of `f64` values) after `field_version`
and then an optional spatial_parent (root, same-instance ancestor UUID, or unresolved).
Translation reads include the nearest Transform parent. Only movable roots carry an origin.
Review projects authored values into runtime f32 coordinates before comparing. Write guards
use raw runtime values and versions. Missing JSON
origins default to absent. Postcard peers must negotiate v1 before reading the layout.
Session protocols require matching peers and carry no save migration guarantee.
