# ADR-021 — GridMap3d chunk products and fixed-step publication

- Accepted on 2026-12-30 for the next-generation contract.
- Wave 0 delivers the bridge declarations and three experiments. Schema v2 and product
  builders land in later waves. The current schema and the Frontier example stay intact here.

## Context and decision drivers

Lantern Crossing needs editable terrain, repeated props and a crossing that can open or close
while agents move. A single edit can change a neighbor's exposed faces, physical support and
navigation portals. Streaming and rollback can replace the same coordinates while work runs.
We need one authoritative map, bounded rebuilds, stable identities and a portable shipping graph.
[ADR-001](ADR-001-workspace-and-dependency-law.md) governs dependencies and
[ADR-013](ADR-013-nested-prefabs-and-world-streaming.md) governs region lifetimes.

## Decision outcome

### Fork 3B — Own the adapters in `nara_gridmap_3d_bridge`

`nara_gridmap_3d` owns pure grid operations, resolution and backend-independent products.
The thin bridge selects deterministic plugins through `GridMap3dPlugins`. Each adapter runs
only with its prerequisites. The facade activates the group with `gridmap-3d` and weakly
forwards subsystem features. The measured required/full workspace depths are 7/15 edges.

| Adapter | Consumer and boundary |
| --- | --- |
| `render` | Shared `nara_render_data` and `nara_render_data_3d/runtime` only. The host owns WGPU, windows and `nara_render_3d`. |
| `physics` | `nara_physics3d` with default features disabled. The host selects Rapier or Baryx. |
| `nav` | `nara_nav/3d`. Shipping excludes `nara_nav_bake`, `rerecast`, `spade` and `hodox-grid`. |

The grid feature alone supplies render data. Physics and navigation require their corresponding
facade features. Flat, headless and 2D Cook profiles exclude the bridge.

### Schema v2 and immutable inputs

- Encode a bounded, versioned `Bytes` payload per chunk in canonical cell order. Use Euclidean
  division for signed coordinates. Validate lengths, index arithmetic and budgets before allocation.
- Reserve `PaletteId` values `1..=0xFFFE` for pieces. `0x0000` is Air. `0xFFFF` is an inline
  multi-cell follower carrying a checked offset to its anchor. Only the anchor owns piece state.
  Reject dangling offsets, chains, overlapping footprints and unresolved palette entries.
- Use six bits for an orientation in the lattice's fixed table. Cubic `O_h` admits 48 signed
  axis permutations. Hex uses its own symmetry table. Reject unused codes per lattice.
- Transform paired `(coverage_out, occlusion_in)` masks into the same boundary frame before
  culling. Use eight octants for cubic pieces and six sectors for Hex. Cull only coverage
  fully blocked by the neighbor's opposing input mask. Preserve asymmetric and partial faces.
- Resolve an immutable `ResolvedChunkSnapshot` with local cells, neighbor halo, palette revision
  and `external_anchors` for followers owned outside the chunk. Pin the whole piece across all
  touched chunks until all consumers retire it. Load, edit and evict the footprint atomically.
- Capture a `PublicationToken` with map incarnation, chunk coordinate, residency generation,
  input revision and dependency revisions including halo and external anchors. Compare the full
  token at commit. Advance generations on unload, reuse and restore, including A → B → A edits.
  Discard stale completions and release their pins. Counters must fail closed on exhaustion.

### Forks 1A and 4B — Use stock geometry and lighting

- Emit standard `MeshAsset` / `BuiltAssembly3d` products with chunk-local vertices and a separate
  origin transform. Compute repeating UV phase in `f64` from absolute coordinates before reducing
  to local floats. Rebasing preserves texture alignment across positive and negative boundaries.
- Bucket repeated pieces into `64³`-cell regions using `MultiMesh3d`. Split compatible batches by
  effective reflection parity, including parent, piece and instance transforms. Correct winding
  and tangent handedness consistently. Reject singular transforms.
- Default to `CulledOnly`. Opt-in `Greedy` merges coplanar integer-grid faces with identical
  material, orientation, UV and representable AO interpolation. Retain splits at discontinuities.
  Use ordinary indexed triangles. A 17-bit triangle fan adds a second encoding without a proven gain.
- Stock PBR uses `VERTEX_ALPHA_AS_AO` and `INSTANCE_CUSTOM_X_AS_AO`. NMAT v1 bits 3 and 4 map
  to surface word 3 bits 8 and 9. Both default off. Multiply clamped channels into texture AO
  before `surface_override`. Indirect lighting consumes AO. Vertex RGB tint remains independent
  and reserved alpha contributes unity to color, cutout, shadow and selection coverage.
  Opaque stock hosts retain automatic static shadow eligibility. Revisit vertex pulling in Wave 4.

### Fork 2B — Constrain collision products

Greedily merge compatible occupied volumes in three dimensions into `Cuboid` parts of static
`CompoundCollider3d` chunks. Use `ConvexHull` for wedges and convex decomposition for complex
solids. Check final dimensions against Baryx `MIN_SHAPE_THICKNESS_3D = 0.005 m` before publication.
Reject undersized solids with diagnostics. Allow opt-in `TriMesh` only for concave `.glb` or Hex
surfaces. Rapier uses `FIX_INTERNAL_EDGES` within each mesh. Independent cuboids need their own
seam treatment. Reserve `Collider3d::Voxels` for a Wave 4 experiment.

### Lock next-tick committed alignment

`FixedUpdate` orders `NavPlan → GameplayIntent → CharacterMotor → PhysicsStep`. The 3D plugin
runs `DriveCharacters` against committed queries before `SimulateBodies` hydrates colliders,
collects edits and steps the backend. Earlier ECS insertion alone cannot change that query world.

1. Tick T planning, intent and character sweeps use the same previously committed generation.
2. Run `SyncTerrainColliders` after `CharacterMotor` and before `Physics3dSet::SimulateBodies`.
   Flush a validated batch there. The T body step consumes those edits and commits its query world.
3. Publish the matching navigation and gameplay generation at the completed T boundary, visible
   to `NavPlan` and `CharacterMotor` at T+1. Stage incomplete batches for a later tick. Keep the
   old generation on validation failure. Initial terrain requires a commit before the first sweep.
4. Pair `GridMapColliderCheckpoint3d` with the same completed physics and navigation checkpoint.
   Record the tick, map revision, stable chunk/part owners, committed collider recipes, pending
   edits and pin ownership. Restore the set atomically, remap runtime handles, advance the live
   publication epoch and rebuild pending jobs before resuming. Never serialize backend handles.

This adds one tick of motor latency and preserves the existing schedule and single physics step.
A future same-tick design would require a real backend publication phase before the motor.

### Navigation products

Shipping builds `WalkableSurfaceProduct` and `TacticalColumnSpans` from the same snapshot.
Use explicit agent profiles and wall conventions for procedural tiles. Stage incoming tiles and
owner-checked withdrawals with `prepare_tile_replacement`. `decide_batch` commits or rejects all
portal changes together. Tooling supplies `GridMapNavTileBaker` through `set_baker` for geometry
rebakes. Swapping bakers requeues running jobs and invalidates old completions.

## Evidence and consequences

- Offscreen Metal, masked stock MultiMesh, AO 0.25 versus 1.0, gave linear ratios of 1.000
  under directional light and 0.2511 under ambient light for each channel. All silhouettes survived.
- At 60 Hz two 16×1×16 slabs meet at x = 16. Capsule sweeps without autostep matched a 32×1×16
  reference on both backends. A 4 m/s rolling sphere initially gained 0.483 m/s vertical speed
  relative to the reference on Rapier. Baryx passed directly. Rapier now suppresses a redundant
  corner contact only with matching coplanar support from adjacent axis-aligned single-box
  compounds. Per-step position and speed differences stayed within 0.001 m and 0.001 m/s.
  Multi-part, rotated and non-coplanar joins require separate qualification.
- Two disconnected procedural bank tiles became reachable after bridge commit, stayed reachable
  through a rejected mixed replacement and disconnected after accepted withdrawal. Both banks
  remained locally traversable without a runtime geometry baker.
