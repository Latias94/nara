# ADR-010 Unified spatial and HD-2D architecture

**Status** Accepted (Waves 98–99B landed; Wave 100D HD-2D stack pending)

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
- Packed bridge batch v1 and live v1 have a ten-float TRS operation and a two-float XY
  operation. The XY operation requires each axis grant and updates only
  those field versions. Authoring spatial snapshot v1 carries world
  affines. Editor Control IPC v1 consumes the unified snapshot and pose op.

## Camera and environment publication

- One nara.Camera v1 source owns one physical camera per entity. The pipeline selects flat
  orthographic or PBR perspective or orthographic rendering. Both projections preserve the
  spatial basis. The camera stores its effective layer mask and submitted input snapshots
  retain it. Replacing the component or changing pipeline retires its view identity.
- Source hydration preserves runtime bindings and independently edited fields. A conflicting
  pipeline transition leaves the last valid lens and configuration intact. Migrate spatial
  sources first, expand prefab layers, fold the old camera columns and compare effective rows
  before publishing the source set. Both cooked containers reject retired camera IDs before
  applying the unknown-component policy.
- Pixel canvases share a double-precision physical fit with half-open input bounds. Sampling
  is independent of scale. Cameras sharing the window canvas must agree on both policies
  and the virtual resolution. Image targets use their own extent.
- Extract resolves an automatic canvas candidate after visibility propagation. The window
  host publishes it with the presented views. A rejected submission leaves picking on the
  last presentation. Explicit canvas changes and window resizes invalidate stale geometry.
- Frame packets share immutable per-generation overrides. Window presentation confirms a
  submission. Image-only hosts report its outcome through RenderFramePacket::finish_submission.
  A submission stamp alone cannot confirm success. Read overrides from the packet while
  recording commands and from the committed table when inspecting the last submission.
- Migration resolves legacy camera tracks against every original expanded target. Unresolved
  or incompatible shared bindings block the batch. Spatial migration keeps opaque camera
  records intact until the camera pass can fold them into the new schema.
- Compute volume weights from the unshaken observer. Compose each channel from its live base
  in stable priority order. Keep the two largest LUT contributions, including identity, and
  record truncation. Metadata for tilt shift has no rendering effect in this wave.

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
