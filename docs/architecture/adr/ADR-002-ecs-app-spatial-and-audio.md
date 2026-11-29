# ADR-002 ECS, application, spatial state, and audio

**Accepted on 2026-11-24**

- Expose full `bevy_ecs 0.20` through `nara_ecs`, including `#[require]`, component hooks,
  observers, and `ChildOf`/`Children`. Use thin `bevy_tasks 0.20` pools for `Future`-based work.
- Provide `App`, plugins, schedules, `Time`, and graceful `AppExit`. Support both `App::run` and a
  deterministic headless fixed step. Keep a configurable fixed-step catch-up policy.
- Configure nested plugin groups before planning dependencies. Group order settles the order of
  independent plugins. The app ages registered messages at frame cleanup and applies state
  transitions before fixed simulation in frame updates and exact steps.
- Keep 2D and 3D local and global transforms in `nara_scene`. A local transform requires its
  corresponding global component. Both dimensions use the same changed-branch algorithm over
  `ChildOf` and inherited visibility. The root `scene-3d` feature installs the 3D spatial pass.
- Put W3C physical key codes, text, mouse, wheel, touch, and lightweight `ActionMap` in `nara_input`.
  Offer optional native gamepads through a shared `GamepadPlugin`. Gilrs supplies Windows
  Gaming Input and Linux evdev. The macOS main thread owns the GameController provider and its
  ordered callbacks. Controllers exposing `GCDeviceHaptics` can use CoreHaptics for opt-in rumble.
  Remove `nara_gameplay` and its untyped command queues.
  Code-first games install bindings directly and read actions in their systems. A future authored
  binding format can use the same runtime API.
- Put ECS playback, mixer, bus, spatial, and meter types under `nara_audio`. Use `kira` internally
  with a headless mock backend and keep `kira` types out of public APIs and scene data. Desktop
  audio uses CPAL. On Linux, `audio-device` enables ALSA. `audio-pipewire` enables native PipeWire
  with ALSA fallback and is included in the full profiles.
- Run 2D and 3D physics in the fixed simulation stage and publish contacts into one shared queue.
  The `replay` feature provides a fixed-step input resource and compares a game-supplied digest
  after each completed step. The `profiling` feature enables app stage and Bevy system spans.
- Grow `nara_physics2d` from `nara_rapier2d`. Synchronize transforms and collision events in
  `FixedUpdate`. Keep the shared core free of a physics dimension.

Retire `nara_tasks`, the ECS restrictions, `fault_route`, thread-local quarantine, and private
runtime driver tunnels as this phase takes ownership. Qualify the API with the reference game and
a complete 2D example of at most 100 lines.
