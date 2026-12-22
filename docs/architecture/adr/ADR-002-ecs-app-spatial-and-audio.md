# ADR-002: ECS, App Lifecycle, Subsystem Replaceability, and Determinism

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

Games need one ECS model for code, authoring, and simulation. The same fixed-step systems must run
under a window host, on a headless runner, and during replay. Platform services need to be
replaceable without changing game systems.

## Decision Outcome

### ECS and app lifecycle

- Expose `bevy_ecs = "=0.20.1"` through `nara_ecs`, including `#[require]`, hooks, observers, and
  `ChildOf`/`Children`. Enable its `async_executor` and `backtrace` features on non-`wasm32` targets.
  **Enforced** by `ci/check_boundaries.py`, only `nara_ecs`, `nara_ecs_derive`, and `nara_app`
  may depend directly on `bevy_ecs` or `bevy_ecs_macro_logic`, including dev and build dependencies.
  Use thin optional `bevy_tasks` 0.20 pools for `Future`-based work, with multithreaded pools on native.
  Games use `Event`, `EntityEvent`, and `On<E>` through the facade. Use `Allow<T>` for one disabling
  component or `query_including_disabled` to build a query state without world default filters.
- `nara_app` owns `App`, plugins, schedules, game states, `Time`, fixed simulation, and graceful
  `AppExit`. `App::run` uses the selected runner. `App::step_fixed` drives an exact headless step.
  Frame updates use a configurable fixed-step catch-up policy. Exact steps also run `TaskUpdate`
  once per batch before frame intent, so headless runs can poll non-render services. Each state
  boundary snapshots the pending requests at its cadence. Requests from lifecycle hooks take
  effect at the next boundary for that state.
- Configure nested plugin groups before dependency planning. Group order breaks ties among
  independent plugins. `PluginGroupBuilder::disable_id(PluginId)` removes a default subsystem so a
  project can install its replacement. The non-generic `AudioPlugin { device: bool }` uses one ID
  for device and headless modes. App diagnostics report lifecycle failures through typed errors.
- `requires_plugins` supplies mandatory edges. `after_plugins` orders a plugin after active
  predecessors. `optional_requires_all` skips a plugin unless every prerequisite is active.
  Build and finish follow the planned order, and shutdown reverses it. The planner rejects cycles
  and adding a predecessor after a plugin that declares it has already built.
- `WinitApp::suspended()` clears `native_resumed` and stops native frame requests and presentation
  until resume. Winit owns surface and event-loop lifecycle through its public runtime adapter.

### Spatial state, input, and replay

- `nara_scene_data` owns `Transform`, `GlobalTransform`, and optional `RenderOrder2d`.
  One `SpatialPlugin` publishes changed affine, painter-order, and visibility branches over
  `ChildOf`. Fixed simulation reads the publication after preparation and writes local poses in
  `SpatialFixedSet::TransformWriters` before `SpatialFixedSet::Propagate`. Presentation and
  Extract follow [ADR-010](ADR-010-unified-spatial-and-hd2d-architecture.md).
- The camera source installer runs once per app. TaskUpdate publishes camera writes after scene
  updates and asset publication in the Cameras phase. Property edits reconcile before fixed
  CameraControls, PostUpdate CameraRig and Extract camera preparation, even at zero frame delta.
  CameraSolve precedes ragdoll proxy synchronization and origin rebasing. Extract collects PBR,
  reflection and flat views in order. Only a successful merge advances the view generation.
- `OriginExempt` marks independent coordinate domains. The spatial plugin validates the hierarchy
  before rebasing movable roots. The nested schedule refreshes attachments before capturing
  per-entity displacement. Rebase handlers receive committed globals, captured displacement,
  and the new generation as resources. The message follows the handler transaction.
- `nara_input` owns W3C physical key codes, text, mouse, wheel, touch, and `ActionMap`. Games
  install bindings in Rust and consume typed actions in systems. Future authored bindings can
  use the same API. This is the path for features previously handled by `nara_gameplay` queues.
- Optional `GamepadPlugin` uses Gilrs for Windows Gaming Input and Linux evdev. The macOS main
  thread owns GameController and ordered callbacks. Controllers exposing `GCDeviceHaptics` can
  opt into CoreHaptics rumble.
- `replay` supplies fixed-step input and compares a game-supplied digest after each completed step.
  `nara_core::DeterministicRng` provides a seeded deterministic stream for gameplay and authored
  rules. `SimClock` selects the real, virtual, or fixed time domain. `FixedSimSet` orders input,
  route planning, gameplay intent, character motors, physics, animation sampling, root motion,
  and transform commit. Physics uses the pose available at the start of its stage. Fixed
  animation and root motion can supply targets for the following tick. `profiling` adds app-stage and
  Bevy system spans. Use both reference games and the 100-line first-game example to qualify the
  public API. See [the replay contract](ADR-008-agent-tooling-and-verification-contract.md).

### Physics, navigation, and audio

- `nara_physics2d` and `nara_physics3d` step Rapier `=0.36.1` in `FixedUpdate`. `nara_physics`
  owns rigid-body modes, collision filters, and shared area and jump rules. Each dimension
  owns its collision, sensor, contact, force, and area messages and their native vector types.
  Sensor overlaps publish sensor edges. `App::add_fixed_message` advances the buffers per tick.
  Equal-priority areas, equal-distance hits, and floating-origin anchors order by authored UUID
  and fall back to ECS entity order for entities without an identity.
- `nara_nav` loads `NavMesh2d` and `NavMesh3d` products under independent `2d` and `3d` features.
  Each queries triangle portals and steers agents in its dimension. Fixed ticks latch the shared
  `NavRepathConfig` resource (default 32 searches per tick per dimension, clamped `>= 1`, falling
  back to 32 if absent, captured and restored deterministically in rollback checkpoints) and serve
  agents in deterministic priority/entity order. `nara_nav_bake` provides Spade and Recast for Cook,
  and supplies dynamic rebakes through the runtime's `NavTileBaker` contract.
- `nara_audio` owns ECS playback, streams, mixer buses, spatial audio, and meters. Kira remains
  behind that API and supplies a headless mock backend. Native output uses CPAL, with ALSA via
  `audio-device` on Linux. The full profiles keep `audio-device` portable without PipeWire headers,
  while `audio-pipewire` opts into native PipeWire with ALSA fallback.
  Browser devices use WebAudio.

## Consequences & Trade-offs

- Fixed-step, headless, and hosted execution share game systems and input semantics. The app must
  preserve schedule order and stable simulation inputs to make digest comparisons meaningful.
- Bevy retains responsibility for archetypes, queries, change detection, and scheduling. Nara
  profiles extraction, GPU uploads, and physics synchronization before changing the ECS itself.
- Thin Bevy task pools and typed app lifecycle errors cover the roles once served by `nara_tasks`,
  ECS restrictions, `fault_route`, thread-local quarantine, and private runtime driver tunnels.

## Considered Options

- **Bevy ECS with replaceable plugins**. Accepted for mature queries, scheduling, change detection,
  and hierarchy semantics that games already use.
- **Custom general-purpose ECS**. Rejected because rebuilding those semantics has a high maintenance
  cost. Revisit only if ECS itself costs at least 20% of the CPU critical path across at least two
  real workloads on at least two platforms and a same-semantics prototype is at least 2× faster.
- **Fixed singleton subsystems**. Rejected because games, tests, and platform hosts need to replace
  services through plugin IDs and explicit schedule dependencies.
