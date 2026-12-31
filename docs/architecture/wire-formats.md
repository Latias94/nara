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
| `HODXBN` | hodox-cook / nara_nav | Bare v1 bundle (six-byte magic, u16 version, u64 payload length) with profiles, tiles, seams and links. NPAK tags 29 (`NavMesh2d`) and 19 (`NavMesh3d`) select XY and XYZ respectively. |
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
| Reelback 0.2.0 | nara_net uses Reelback room framing, typed wire schemas and the application records below. |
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

### Multiplayer admission and framing

DW-5 native and portable core covers authenticated native UDP, simulated links and portable
records. Browser transports and 8–64 player interoperability have separate exit criteria.
Nara pins `reelback 0.2.0` and `verim 0.4.3`. Native `reelback-ws` uses rustls with `webpki-roots` for WSS.
Native endpoints use Reelback UDP with a pinned server public key, a pre-shared key and application authentication.
One poller routes fast input and state, reliable ordered control and reliable bulk transfers.
Peer state belongs to a generational session. Reconnection requires fresh admission and baselines.

[Nara application records](../../crates/nara_net/src/schema/manifest.rs) use little-endian
integers. Reject unknown magic, modes, layout versions, truncated records and trailing bytes.
Never try a second decoder after a version failure. Peers must agree on the entire
`HostManifest` before simulation. Its 195 bytes appear in this order.

| Field group | Wire representation |
| --- | --- |
| Header | `NHM1`, u8 mode (1 arena, 2 authoritative, 3 relay) |
| Timing and input | u64 fixed step in nanoseconds, u64 seed, u16 input layout, u16 seat limit, u16 quantization version |
| Identities | Four 32-byte values for the Reelback schema fingerprint, content, AI/navigation and ordered string dictionary |
| Physics | u32 backend tag, f32 pixels per metre (zero when absent), four u64 capacities for bodies, shapes, pairs and pages |

Mode A verifies the peer manifest before binding a player to an arena session. Mode B first
sends `0x47` plus the 32-byte readiness fingerprint over the protocol version, schemas and
registered layouts. The ordered `InGameConfirmed` reply is exactly four u8 fields in order,
`[0x48, ROOM_PROTOCOL_VERSION (1), target_buffer_ticks, max_future_ticks (1..=255)]`.
The application `HostManifest` separately carries `SchemaTable::fingerprint()`.
The client then exchanges manifests over ordered application messages
(`0x58`). The server admits a session after verification and successful reply enqueue.
Mode C can bind the BLAKE3 manifest digest to the application ticket via `ManifestAuth`.
Relay updates carry authority epoch, state sequence and teleport epoch. The self-contained
payload starts with a u64 simulation frame and fits in 1,024 bytes including that frame.

### Fixed input

Reelback associates each [`QuantizedInputFrame`](../../crates/nara_net/src/input.rs) with a
player and `BeforeFrame(F)`. Nara runs fixed tick `F + 1` and reports `CompletedTick(F)`.
The record starts with u16 layout version 1 and a flags byte. Bit 0 includes a continuous
sample and bit 1 requests a replay buffer clear. The following arrays have u16 counts and
appear in order as held actions, optional continuous actions, ordered edges, hold progress,
seat discards and ordered host messages. Action keys use a u32 seat and two u16-length UTF-8
strings for action and context. Value tags 0, 1 and 2 select a button byte, i16 axis and
pair of i16 axes. Axis codes exclude `-32768`. Two-axis codes must decode inside the unit
disk. Progress uses u16. Up to 16 messages each carry a u32 type tag and a u16-length
payload of at most 256 bytes.

Check the complete encoded length before committing input. Mode A requires at least 50 bytes
of usable MTU and reserves 17 bytes for framing. Mode B limits input to 1,024 bytes and the
available path budget after room framing. Retry the same sample on backpressure.

### Authoritative replication

With `PiggybackOnState`, a fast-lane datagram may start with a 36-byte input ACK prefix
including tag `0x55`, followed immediately at offset 36 by the entire `0x54` batch. The prefix
contains the tag, a u8 contiguous-tick presence flag, u64 contiguous tick (zero if absent),
u64 bitmap, i16 clock error, u64 simulation tick and u64 feedback sequence, little-endian.
Reliable fallback keeps the ACK separate from the latest-state batch.

Reelback 0.2.0 state batches use a 14-byte header with tag `0x54`, a u8 record count,
u32 batch ID and u64 completed tick. A record identifies an entity by session slot or by
its full network ID, incarnation and spawn generation. Variable-length integers encode the
schema and apply group, current revision, optional baseline distance and payload length.
Reelback owns bit packing, ACK masks and full, field-mask or residual payloads.
Only acknowledged, resident baselines can support deltas. Missing
baselines require full repair. Clear old baselines on scope exit.

The [complete ECS projection](../../crates/nara_net/src/schema/ecs.rs) uses fixed-width
schema words. A leading Boolean indicates presence. Removal sends zero for every word.
Strings use dictionary IDs agreed at admission. Partial observer updates merge only delivered
fields and clear revoked fields. A complete cut requires every bound record, including removals.
Check the full recovery size before publishing any smaller incremental update.

[`AuthorityCutV1`](../../crates/nara_net/src/rooms/authoritative.rs) uses `NAC1`, u32 scope,
u64 completed tick, u32 required structural epoch, u8 zero-based part index, u8 part count
(1–64), then u16 member and entry counts. Every part repeats the same sorted unique member
keys. Entries carry a key, u64 spawn generation, u64 component ID, u64 revision, u8 view and
u16 count of u32 words. Each count is bounded by 4,096. The entire group fits in 256 KiB.
Reject conflicting duplicates, inconsistent generations and missing members. Wait for all parts
and the required structural epoch before applying the cut at the next frame boundary. The queue
supports eight scopes and 32 retained cuts per scope. Overflow requires resynchronization.

### Portable checkpoints and bulk transfer

[`NARA_PORTABLE_V1`](../../crates/nara_net/src/portable.rs) starts with `NARANET1`,
manifest and canonical state digests, validated fixed clock, match and authority domain,
delivery watermark, checksum basis, RNG state and running prefix. Sorted identities include
incarnation, spawn generation, authority epoch and optional prediction key (tag 2, owner, input
tick and local sequence). Sorted participant sections use a u8-length ID and u32-length payload. A final BLAKE3 digest covers
all preceding bytes. Defaults allow 65,536 identities, 128 sections, 5 MiB per section and
8 MiB total. Verify the match, delivery boundary, participant set, frame and state digest in
a candidate application before publication. Reject tainted worlds.

A networked physics section carries the native Reelback Baryx checkpoint, the Nara
companion data and the native byte length as a trailing little-endian u32. The companion
starts with the full state digest. The combined payload must fit the host envelope limit.

The built-in `nara.fixed.v1` section carries fixed actions, buffered presses, world origin,
spawn counter and entity rows in stable identity order. Rows store network keys or authored
UUIDs, parent ordinals, disabled flags and local/global poses. The candidate factory supplies
matching entities and components. Import validates keys and rejects cyclic or invalid parent
links before installing relationships. Each registered message section includes the current
fixed event log and pending messages. Engine and game participants must supply codecs for
their remaining state before portable admission. Arena exports only after delivery reaches
the committed frame. Resume checks the negotiated anchor and watermark against the envelope.

[`NBK1`](../../crates/nara_net/src/drivers/chunked_bulk.rs) divides a transfer into at most
65,536 reliable bulk messages. The 84-byte header contains the magic, four u64 values
(transfer ID, basis token, origin frame and checkpoint frame), three u32 values (total bytes,
stride and part count), a 32-byte BLAKE3 checksum of that prefix and the full payload, then
a u32 part index. Each message must fit the path's `PayloadLimits.max_reliable_message`.
Defaults reserve at most 8 MiB per transfer, 16 MiB per peer and 64 MiB globally, with 256
active or recently closed transfers and a 30-second timeout. Accept out-of-order parts and
identical duplicates. Reject conflicting headers, bytes or geometry. Decode only after complete
reassembly and checksum verification.

### Navigation and AI rollback

`RollbackWorldRunner` installs `navigation-2d` for `Nav2dPlugin` and `navigation-3d` for
`Nav3dPlugin` or `TiledNavMesh3dPlugin`. Install preloaded queries directly in the fixed
simulation and use deterministic tile baking. Keep asynchronous `AssetPlugin` publication
outside that simulation. Give networked agents and obstacles a stable `EntityIdentity`.
The candidate factory must install the same committed products, baker, entity bindings and
plugin configuration. Networked Baryx bodies must have their authored topology initialized.

Each [navigation section](../../crates/nara_nav/src/portable.rs) starts with `NARNAV`,
little-endian u16 version 2, a u8 dimension and a u32 entity count. A trailing BLAKE3 digest
covers the preceding bytes. Agent, obstacle and `NavObstacleIsland` component rows use stable
entity ordinals. Each attachment row stores the island ID as a u64. Steering history maps
obstacle ordinals to the island incarnation, source position and attachment frame used for
both avoidance and carving. A new occupant of the same island slot gets a fresh binding.

Mounted roots carry `HODXCP` v2 frames with stripped `HODXBN` products interned by digest.
Each root binds its own products, including runtime island tiles. Decode verifies the installed
base tiles and their profiles independently of extra island products. The host retains up to
1,024 ordered publications and the start of the uninterrupted suffix of carve edits.

A path stores the retained root and filter, logical `CorridorState`, publication sequence and
waypoints. Planar paths also record the pose revisions of the moving islands they visit.
`CorridorState` contains ordered visits followed by the island-local goal. Each visit stores
the surface key, effective area and rate, product fingerprint, optional dependency fingerprint
and a tagged entry. Tag 0 stores the local start. Tag 1 stores the portal edge, optional seam
and interval. Tag 2 stores the world-local link key, direction, departure and arrival surfaces,
rate and both original world anchors. Local points use three f64 coordinates with XY embedded
as XZ for planar routes. Decode checks the cumulative budget, rebinds the logical corridor
and verifies canonical re-encoding before publishing with fresh authority. `portable_checkpoint()`
exposes committed Hodox state for `HODXDL` v2 comparisons. A full restore also needs the host section.

Enable `ai-nav-2d` or `ai-nav-3d` and install the matching `NavSpatialBridge2dPlugin` or
`NavSpatialBridge3dPlugin` after `AiPlugin`. Use one bridge per field. A populated tiled
world takes precedence over a standalone 3D query. `NavFlowGridMapping` supplies the source
origin, spacing and costs. The flow configuration supplies grid dimensions and floors.
The bridge reads committed publications after `NavPlan`, rebuilding on a source switch or
a missed sequence. `AiSet` stages the result for publication on a subsequent fixed tick.
Register a `PortableParticipant` for `AiAgent::KEY` wrapping `AiSnapshot::capture` and
`AiSnapshot::from_bytes`/`restore_world` on both runners when using AI with `net-rollback`. The
`KRISIXCP` host section stores directed portals and the next publication sequence alongside
the spatial field state. See the [Gate B replay](../../tests/hodox_gate_b/rollback.rs).
