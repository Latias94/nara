# Changelog

Changes are grouped by release using [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.1.0]

### Added

- The `0.1.0` engine suite and the `headless`, `2d`, `3d`, `full-2d`, and `full-3d` profiles.
- Fixed-step 2D and 3D runtimes with Rapier, replay, and Night Relay and Relay Vault reference games.
- Interpolated physics poses, ECS character motors, and dimension-tagged physics events delivered
  on fixed ticks. `ActionTrigger` recognizes holds, taps, and chords, and `ActionBuffer` retains presses
  per seat. ECS window settings synchronize with Winit at runtime.
- A shared compiled render graph, 2D lights and particles, and 3D metallic-roughness PBR. The 3D
  path includes HDR IBL, directional cascades and local shadow atlases, 4× MSAA, skinning, custom
  `ShaderMaterial3d`, bloom, and ACES tone mapping.
- `RenderLayers` in 2D and 3D, 2D spotlights and trails, and 3D shadow controls, trails, textured
  decals, and `LodGroup3d`.
- Modular WESL shaders with shared math, color, BRDF, and fullscreen helpers. Cook lowers
  authored WESL to validated WGSL for shipping games.
- NPAK v1 archives with v1 cooked formats and a local `NIC1` cache for import bundles and their
  input manifests.
- Baozi import of glTF, GLB, OBJ, PLY, and STL with compound hot reload and BC4, BC5, and BC7
  mip baking. Cook and Export preserve glTF morph animation, camera and light attachments,
  unlit, clearcoat, sheen, and per-slot UV transforms for the runtime.
- Spawn a cooked model hierarchy with `ModelScene3d::new`, look up its named animation clips, and generate static mesh bounds or triangle colliders. Author 3D cameras, lights, meshes, physics, and spatial audio in RON scenes and prefabs. The geometry API includes cylinders, cones, tori, icospheres, and quads.
- Attach `Fog3d` to a camera or author `nara.Fog3dSource` in a scene. Fog supports linear, exponential, and exponential-squared distance curves, height falloff, and directional sun scattering.
- Render cooked glTF Unlit, Clearcoat, and Sheen materials and per-slot UV transforms. The PBR demo loads cooked model hierarchies through `ModelScene3d`.
- Animate dense and sparse 3D morph targets with `MorphWeights3d`. Shading, depth, and shadows share the deformed pose.
- Desktop audio with spatial attenuation curves and streaming playback controls, Windows and Linux
  Gilrs, and macOS GameController with CoreHaptics for supported devices. Use `audio-device` for
  portable ALSA builds on Linux or `audio-pipewire` for native PipeWire with ALSA fallback.
- Hostless Fret game UI with ECS bindings, typed Cook assets, and window, offscreen, and world-space
  overlays, including interactive `WorldUi3d` components. The native scene editor now uses
  `fret-host` and `dockspace` in place of the former Open-GPUI shell.
- Enable `debug-hud` and add `UiDebugHudPlugin` for F3 frame and GPU pass metrics and F12 inspection of game UI geometry.
- Orbit, fly, and spring-arm cameras, with sphere-sweep collision for third-person follow. `RayPick3d`
  routes pointer input through the presented Fret overlays before collider and opt-in mesh picks.
- `nav-2d` and `nav-3d` load dimension-specific HODXBN v1 surfaces for any-angle paths. Agents support
  RVO avoidance, dynamic obstacles, and off-mesh links. Cook bakes `.nav2d.ron` and `.nav3d.ron`
  recipes. `nav-bake-2d` and `nav-bake-3d` expose the bakers in Rust.
- Relay Vault exercises world-terminal input, visor morphs, spatial footsteps, a navigation patrol,
  and objective outlines, fog, GTAO, decals, and pulse particles.

### Migration from development snapshots

- Replace `nara::render` with `nara::render2d` for 2D rendering APIs. Shared frame types live under
  `nara::render_core`.
- Replace `GilrsInputPlugin` with `GamepadPlugin`. For standalone Linux games using `DefaultPlugins`,
  opt into the evdev backend with `with_process_owned_gamepad(true)`. The worker shuts down at
  process exit. Pass `false` for input without rumble, or select `GamepadPlugin::process_owned`
  directly when assembling a custom plugin group.
- Enable `save` explicitly when using cooked scenes in a minimal profile. Both full profiles
  include `save` and expose `IndexedDbSaveBackend` on browser Wasm.
- In scenes and prefabs, use `nara.RigidBody2d` or `nara.RigidBody3d` with a shared `mode` field.
  The modes are `Static`, `Dynamic`, `KinematicPosition`, and `KinematicVelocity`. For example,
  a position-driven body is authored as `(mode: {"KinematicPosition": ()})`.
- Read collision, sensor, contact, force, and area messages during fixed simulation. Use
  `PhysicsDimension` to select events when both physics plugins are active.
- Build synthetic input with `InputEdge::new` or `InputEdge::primary`. Use `with_keyboard_context`
  to record layout information when forwarding native key events or their paired text.
- Declare custom `RenderPass::scratch_textures` from its world and frame packet before preparation.
  The renderer uses that declaration to check the whole submission's texture capacity.
- Opaque 2D material hooks must preserve sprite coverage. Use a non-opaque alpha mode if a hook
  changes coverage or discards pixels.
- Mount a named Fret template with `UiDocument` or `mount_ui_asset` when migrating game UI. Use
  `UiActionEvent` and typed data bindings for interaction.
- Resume an unfinished `WinitSession::into_retired` result through its boxed session. Use
  `RuntimeTimeContinuationError::fault()` to inspect the runtime fault in a failed continuation.
- Match `ProjectError::PrefabDependent` and `ProjectError::AuthoredDocument` as tuple variants.
  Their context holds the document path, and `Error::source()` exposes the original typed error.
- Specify `time_sync: BlendTimeSync::Independent` in existing `Blend1DNode` and `Blend2DNode`
  literals to keep their independent clocks. Use `Phase` for clips that share a gait cycle.
- `RootMotion3d` includes the parent chain below the graph owner. If an armature scales a local
  step from one unit to two, the delta now reports two units. Remove the controller's extra
  conversion through those same parents.
- `CustomPostProcess::new` selects targets with world views. Use `with_target_filter` to opt in a
  target without world views.
- Resolve crates.io `wgpu = "=30.0.2"` across Nara and Fret so the native editor and the scene
  viewport can share a WGPU device.
- Reselect explicit references to glTF meshes, skins, and unnamed or duplicate-name clips and to
  OBJ meshes. Rebind references to glTF and OBJ model-node UUIDs from development snapshots.
- Delete `.nara/cache/` and re-run Cook or Export to rebuild `v1` cooked archives and unified `NIC1`
  import cache entries from pre-`v0.1.0` development snapshots.

### Platform verification

Windows desktop paths have native verification. Linux software Vulkan passed under WSL2 and in
the hosted render, overlay, and Relay Vault jobs. Apple M4 hardware passed Metal rendering,
native Relay Vault and Fret windows, and a CoreAudio playback and pause test. The macOS hosted
workspace and gamepad state tests passed.
The [release verification record](docs/plans/v2-refactor-master-plan.md#v010-release-candidate)
tracks native Linux and macOS hardware sign-off.
