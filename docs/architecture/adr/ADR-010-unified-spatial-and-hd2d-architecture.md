# ADR-010 Unified spatial and HD-2D architecture

**Status** Proposed for Wave 98

## Context

Nara currently propagates separate planar and volumetric transforms. Planar
draw depth accumulates along the hierarchy. Volumetric Z participates in
affine composition and depth testing. HD-2D scenes need both semantics on
one hierarchy, including transparent relay entities and reflected geometry.

## Decision

- `nara_scene_data` owns `Transform { translation: Vec3, rotation: Quat,
  scale: Vec3 }` and derives `GlobalTransform(Affine3A)` and inherited
  visibility. The `nara.Transform` Schema starts at version 1. The default
  and authoring initial value are identity.
- The spatial pass composes parent and local affines. Planar rendering and
  picking use the XY origin and basis columns directly. Signed scale,
  reflection and shear survive extraction. `z_angle()` projects orientation
  for planar consumers and has no round-trip guarantee.
- `nara.RenderOrder2d` v1 is optional. Its fields are `layer`, `sub_order`,
  `y_sort_offset` and `sort_group`. Only `sub_order` accumulates along
  `ChildOf`. Missing components contribute zero. Derived order storage
  belongs to entities that opt in. An empty population adds no entity scan.
- Pure 2D draws use the resolved painter key for sorting and light receiver
  Z filtering. 3D and HD-2D geometry use spatial depth with Reverse-Z.
- `SpatialPlugin` installs one propagation implementation and the origin
  barrier. A `FloatingOrigin3d` anchor opts in. `nara.OriginExempt` v1
  marks the root of a coordinate domain and covers all descendants.
  A shifted transform cannot be an ancestor of that domain root.
- Startup orders scene setup, deferred commands, spatial publication and
  readers. Fixed update restores presentation state, prepares and publishes
  simulation inputs, runs simulation, commits transforms, processes origin
  rebasing and releases pose consumers.
- PostUpdate orders Restore, SpatialPropagateInitial, CameraRig,
  PosePostProcess, SpatialPropagatePose, PublishSockets,
  SpatialPropagateAttachments, CameraBrain, WorldOriginRebase and
  PostRebaseRefresh. CameraBrain publishes presentation poses. Extract
  consumes the published state and has one dirty fallback for late changes.
- In the nested origin schedule, root shifts and spatial propagation run
  before `OriginRebaseRefreshAttachments`. Attachments publish in dependency
  order before displacement capture. Handlers consume the captured poses
  and the new origin generation before the rebase message is emitted.
  Socket publication retains double-precision parent-relative affines.
- Rapier 2D owns scalar-angle solver poses. ECS reconciliation uses change
  stamps and saved Transform values. XY writeback preserves geometric Z
  and scale. Animation preserves unwrapped scalar Z and Euler tracks until
  the final quaternion write.
- Rollback writes a canonical quaternion hemisphere and positive zeros.
  Replication can use compact application Schema DTOs. Replica retirement
  stages detachment and world-pose promotion before linked ECS despawn.
  An unrepresentable promotion fails before committing the packet.
- Source migration rewrites old component IDs, overrides and property
  tracks. NSCN and NPRF reject retired spatial columns at validation.
  Migration compares expanded poses, including required components.
  Graph migration preflights legacy additive scale curves before rewriting
  their clips. Cook regenerates products against the new Schema set.
- Packed bridge batch v2 and live v4 have a ten-float TRS operation and a two-float XY
  operation. The XY operation requires each axis grant and updates only
  those field versions. Authoring spatial snapshot v2 carries world
  affines. Editor Control IPC v2 consumes the unified snapshot and pose op.

## Consequences

The spatial layer stays headless. Physics, navigation and rendering retain
their independent backends and features. Authoring and shipping packages
use one Schema and one hierarchy. Retire the dual spatial types, helpers
and plugin registrations in the Wave 98 integration branch.

## Verification

Require a clean strict schedule for 2D, 3D and combined apps. Qualify
hierarchy edits, shear and reflection, painter-order lighting, fixed-step
interpolation, origin rebasing, animation rest restoration and rollback.
Run Schema round-trips, workspace checks, both locked reference consumers
and browser Wasm checks before merging.
