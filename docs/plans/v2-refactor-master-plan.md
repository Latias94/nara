# Nara and Open-GPUI v2 refactor

Run Phases 0 through 5 in order. Verify each exit gate and commit the completed phase with
Conventional Commits before starting the next. [The architecture overview](../architecture/overview.md)
indexes the accepted decisions. Use the detailed specs in the v2 handoff bundle for implementation.
`04_rfc1_rfc3_rfc5_gpu_editor_ui_seams.md` covers GPU and editor integration,
`05_rfc2_core_runtime_api_and_scale_seams.md` covers runtime, and
`06_rfc4_schema_scene_prefab_and_cook_spec.md` covers authoring and cooked formats.

| Repository | Refactor branch | v0 baseline |
| --- | --- | --- |
| Nara | `refactor/v2-clean-architecture` | `legacy/v0-imgui-reference` |
| Open-GPUI | `refactor/v2-slim-wgpu` | `legacy/v0-pre-slim` |

Use Windows and PowerShell for the local desktop gates. Use Rust 1.95 and edition 2024, reuse
`target`, and run one Cargo command at a time per checkout. Set `CARGO_BUILD_JOBS=1` for substantial
local builds. During integrated development, use an explicit local Cargo override for the affected
Open-GPUI crates and keep the resolved WGPU source and version identical in both repositories.
Keep `repo-ref/` read-only.

Measure reductions against the tagged trees with the same package and source-counting rules for
both revisions. Report tracked project Rust source and workspace package counts separately from
vendored, generated, documentation, and fixture data. Record wall-clock CI time with its cache
state, runner, and job set. Local estimates and measured hosted runs are different evidence.

## Phase 0 — Preserve the baselines and reset the contracts

**Entry.** Inspect both checkouts. Preserve any Dialogue Graph and GPUI prototype work before
creating the refs. On the supplied `main` baseline the prototype is already tracked at
`tests/fixtures/gpui-engine-consumer/`.

- Create both annotated baseline tags and their v2 branches. Remove identified compiler dump and
  untracked trybuild output files.
- Retire v0 ADRs, plans, knowledge, audits, research, and benchmark records from the v2 worktree.
  Preserve the Design Kit v0.4 subtree byte for byte. Introduce the overview, eight short ADRs,
  this roadmap, and the new agent entry point.
- Keep the guide and four benchmark inputs still consumed by v0 root tests until the tests are
  retired. Historical links in retained v0 material refer to paths in the Nara baseline tag.

**Exit.** Both working trees are clean. Both annotated tags resolve to the original commits.
Nara's `docs/` contains at most 20 Markdown files. The root workspace compiles and the tracked
Rust sources, Cargo configuration, and Design Kit match the baseline.

## Phase 1 — Remove superseded code and contract tests

**Entry.** Phase 0 exit gates pass.

### Nara

- Remove the empty audio, tooling, source-tool host, and editor canary directories where present.
- Retire the ImGui and drawn editor frontends, native shells and entry points, and
  `vendor/dear-imgui-wgpu`. Retain reusable typed `value_draft` and field draft logic for Phase 4.
- Remove the unused WGPU test renderer and `history*` implementation and Winit accessibility
  integration. Replace the `vendor/notify` patch with upstream `notify`. Retain `vendor/winit` with
  the native retirement criteria in [ADR-007](../architecture/adr/ADR-007-editor-architecture-and-ui-seam.md).
- Retire synthetic boundary fixtures and reverse trybuild tests that assert removed constraints.
  Keep the Dialogue Graph prototype recoverable from the v0 tag. Preserve useful coverage of
  game behavior in `reference-game`, `samples/two-level-game`, and focused crate tests.
- Remove the v0 editor host and authoring modules from root `nara`. Move reusable headless draft
  parsing and editing state into `nara_editor_core` and preserve the rest of the prototype in Git.
  Eliminate the editor feature path from every game target. Keep the game runtime, project CLI,
  and editor-independent format tests buildable.
- Reduce CI to format, workspace check and focused tests, reference-game, and portable Wasm core.
  Check WGPU identity, runtime dependency direction, and additions of private tunnels, process
  aborts, and teardown leak workarounds. Enforce zero remaining instances after the owning runtime
  and GPU replacements land.

### Open-GPUI

- Remove legacy docking and obsolete Zed, canvas, mobile, and web packages. Remove callers and
  dependencies tied to the retired surfaces. Retain the Windows WGPU native example and the desktop
  text, input, accessibility, and windowing needed in Phase 2.
- Align manifests and lockfiles with the Nara WGPU pin. Keep `dockspace` and the native docking
  path intact for the editor workflow.

**Exit.** Both workspaces resolve with the named obsolete editor and desktop UI code removed.
Nara passes the locked workspace check, focused core tests, portable Wasm compilation, and the
reference-game checks. Open-GPUI's Windows `examples/wgpu-native` example builds and runs with the
same WGPU source and revision. Use the Phase 1 job set to assess the 25-minute cold CI estimate.
Phase 3 owns the 15-minute cold CI target. The renderer, runtime, platform, and widget changes
scheduled in Phases 2–4 account for the remaining package and source reductions.

### Phase 1 baseline comparison

Counts cover Rust files tracked in each repository. Project source includes tests and examples.
Fixture source counts Rust files under `fixtures/` and `.golden.rs` files. Both exclude vendored
code, documentation, local build outputs, and reference checkouts. Workspace packages include
examples and tooling listed as members. The `crates/` column counts only members in that directory.

| Repository | Workspace packages | Packages under `crates/` | Project Rust lines | Fixture Rust lines |
| --- | ---: | ---: | ---: | ---: |
| Nara | 39 → 38 | 37 → 37 | 1,238,943 → 827,547 | 196,631 → 6 |
| Open-GPUI | 47 → 28 | 38 → 22 | 1,051,969 → 678,381 | 12,227 → 10,496 |

Nara removed 21 fixture directories and reduced project and fixture Rust lines by 42.4 percent.
Open-GPUI reduced project and fixture Rust lines by 35.3 percent. Both workspaces and the Nara
game lockfiles resolve WGPU 30.0.0 at `cddb2f5d80dc0009b2ef6767635140cacf90a007`.

### Phase 1 verification

On Windows 11 with Rust 1.95.0, both workspaces passed their locked all-feature, all-target
checks. Nara passed the Wasm `runtime-core` check, 1,116 core tests, 715 focused watcher, render,
window and process tests, 17 two-level continuity tests, 30 reference-game tests with desktop
enabled, and six CLI and reference-game contract tests. The generated-project test built the
independent game. The reference game's real Windows window passed `--verify-first-present`.

Open-GPUI passed 82 core utility tests, three independently locked consumer checks, all seven
native WGPU example smokes, and the Dockspace editor's native and recovery smokes. The native
runs used an NVIDIA GeForce RTX 4090. The Linux and macOS jobs remain part of hosted verification.

On November 25, 2026, the Nara CI commands passed locally on Windows 11 with an i9-13900KF,
Rust 1.95.0, one Cargo build job, and an empty Cargo target directory per job. The commands reused
the downloaded registry and Git sources. Formatting took 47 seconds, the workspace job took
9 minutes 18 seconds, the reference-game job took 6 minutes 3 seconds, and the Wasm check took
1 minute 53 seconds. The serial total was 18 minutes. GitHub-hosted timing, including the Linux
job and runner setup, remains to be measured.

## Phase 2 — Unify GPU and desktop platform integration

**Entry.** Phase 1 passes and RFC-1 defines the shared GPU and color contracts.

- Implement [ADR-003](../architecture/adr/ADR-003-shared-gpu-rendering-and-color.md) in both
  repositories. Replace the Windows D3D11 and macOS Metal renderers with `gpui_wgpu` while retaining
  DirectWrite, CoreText, IME, accessibility, and native window behavior. Consolidate the platform
  shell in `gpui_platform`. Support shared context injection and peer top-level windows.
- Consolidate Nara's renderer, implement texture and frame buffer reuse, and remove synchronous
  frame submission stalls and device teardown workarounds. Enable dirty tile chunk caching,
  direct game swapchain rendering, and zero-copy viewport import with completion-based leases.

**Exit.** Run a Windows two-window Mode A demo with one shared device and a 120 FPS sprite and
tilemap viewport. Verify mixed-DPI dragging, resize, and CJK IME. Capture steady-state GPU evidence
for zero transient texture or buffer creation, zero full-screen copies, and zero synchronous GPU
waits. Verify direct swapchain rendering in a standalone Winit game with no Open-GPUI dependency.
Qualify the macOS and Linux behaviors on their native platforms before claiming parity.

### Phase 2 verification

The renderer consolidation reduced the Nara workspace from 38 to 30 packages. Open-GPUI's
platform consolidation reduced its workspace from 28 to 24 packages. Both use WGPU 30.0.0 at
`cddb2f5d80dc0009b2ef6767635140cacf90a007`, including the independent shared-viewport workspace.
Using the Phase 1 counting rules, Nara project Rust source moved from 827,547 to 830,883 lines,
and Open-GPUI project Rust source moved from 678,381 to 668,470 lines. The workspaces contain
6 and 10,496 lines of Rust fixtures, respectively.

On Windows 11 with a GeForce RTX 4090 and DX12, the release shared-viewport example presented
animated sprites and 480 tile cells in two peer native windows. A two-second sample on a 144 Hz
display recorded 291 viewport submissions at 144.5 FPS and zero Inspector submissions. The viewport
replayed the same GPUI scene after each image update. The native smoke also verified resize,
paused refresh, and shared-queue completion. A resource-pressure run reproduced a deferred
texture allocation and verified that the viewport keeps its previous image and resumes after
resize. [Example and measurement procedure](../../examples/shared-viewport/README.md)

PIX exported 12 warmed-up Mode A frames with zero in-frame texture or buffer creations and zero
texture copies in the application commands. The symbolized release timing trace found no GPU wait
stacks in steady-state frame work. Forcing WGPU's DX12 `Wait` option on the same executable
produced 83 surface-acquisition wait samples. Frame rate counts native submissions. Scanout is
paced by the compositor.

Windows manual testing exercised Microsoft Pinyin composition and candidate commit, and a viewport
move from 150% to 125% DPI updated its physical render extent. During later automated retesting,
Windows deactivated the secondary outputs just after temporary extension, including with no demo
running. Win32 DPI readback changed for both windows, and the viewport resumed presenting at the
primary monitor's scale. A sustained final-build mixed-DPI drag remains to be repeated on a stable
extended desktop.

The standalone Winit reference game passed six desktop tests and presented its first playable
frame in a real Windows window. Its stock scene and HUD drew into the same swapchain image with
one submission. A separate six-frame PIX capture recorded zero texture-to-texture copies and two
glyph uploads. The standalone dependency tree contains no Open-GPUI packages.

Both locked Windows workspaces passed all-feature, all-target checks. Nara passed 1,059 renderer
tests and 11 targeted native GPU tests, and its portable Wasm core compiled. The Open-GPUI Linux
feature matrix and 212 tests passed on WSL2. Six additional native X11/Wayland tests passed with
isolated Xvfb and Weston displays and Mesa llvmpipe. The macOS platform passed the Apple Silicon
all-feature, all-target cross-check. Native AppKit and hardware Linux results remain separate
qualifications.

## Phase 3 — Rebuild the core and project workflow

**Entry.** RFC-2 defines the public runtime and project API. The Phase 2 native checks listed
above remain open as platform qualifications. Phase 3 work proceeds with those checks deferred.

- Adopt the ECS, task, fixed-step, transform, input, audio, and physics decisions in
  [ADR-002](../architecture/adr/ADR-002-ecs-app-spatial-and-audio.md). Consolidate identity,
  diagnostics, and VFS in `nara_core`. Retire the gameplay queue, task pool, fault routes,
  quarantine, and private runtime driver tunnels.
- Consolidate the five game UI and text packages into `nara_ui`. Move manifests, starters, builds,
  Schema discovery, supervised Play, and the `nara` CLI to headless `nara_project`. Keep the root
  facade within its budget. Phase 3B retires the v0 Scene and pack formats before Phase 5.

**Exit.** Build and test the core workspace and a new reference game using public APIs. Demonstrate
movement, sprite animation, tilemap, collision, sound, and HUD in at most 100 lines. Eliminate private
crate tunnels, process aborts, and intentional teardown leaks in first-party production Rust. Measure
cold CI below 15 minutes.

### Phase 3B: remove the v0 runtime

The Phase 3 package consolidation kept the old hosted scene and pack system alive while its
owners changed. Phase 3B retires it. The v0 tag preserves the two-level game and the previous
reference game. The live reference game, starter, and examples construct their worlds in Rust.

- Delete the v0 root project host, full scene and prefab stack, cooked pack and publication
  contracts, and the NT filesystem capability backend. Keep native Bevy relationships and
  incremental spatial propagation, VFS paths and atomic writing, and typed asset storage.
- Keep the game runnable through Winit and the shared viewport runnable through the same WGPU
  device and queue as Open-GPUI. Retain one-shot GPU ownership and completion where native
  resources depend on it. Publish UI hit-test geometry only after the backend presents it.
- Keep project creation, Check, Schema refresh, and supervised Play. Phase 5 owns the new data
  formats and Cook and Export. There is no v0 project migration feature in the v2 runtime.
- Check the retained features and games with Rust 1.95. Measure the live Rust source against
  `850d419` using the Phase 1 counting rules, and report regular crates above 30,000 source lines.

### Phase 3B source and verification

| Scope | `850d419` | Phase 3B |
| --- | ---: | ---: |
| Project Rust lines, including tests and examples | 804,533 | 144,099 |
| Rust fixture lines | 6 | 0 |
| Root facade | 65,625 | 367 |
| `nara_scene` | 194,014 | 746 |
| `nara_asset` | 42,235 | 5,074 |
| `nara_app` | 26,431 | 4,954 |
| `nara_ui` | 59,974 | 13,926 |
| `nara_render` | 112,337 | 79,204 |
| `reference-game` | 18,954 | 1,356 |

The workspace has 18 packages including the facade and the derive crates. `nara_render` is the
only crate over the review threshold, with 76,796 lines under `src/`. Its stock frame submit and
present skip outer error scopes. Resource creation and custom encoders still have local validation.
Native error-scope completion is polled once, without blocking the frame to await a pending result.

On Windows 11 with Rust 1.95.0, the locked all-feature, all-target workspace check and 1,153
workspace tests passed. Five additional native probes covered HUD pixels, alpha blending, dirty
tile chunks, device loss and GPU resource retirement, and keyboard focus loss. The Wasm core check
and macOS arm64 gamepad cross-check passed. Night Relay drew the first 1152×768 frame with 110 HUD
glyphs. The headless simulation repeated eight identical rounds over 9,320 fixed ticks, including
collision, shield depletion, restart, and escape. The CLI created and checked an independent
starter, refreshed and read its Schema cache, and supervised a two-round run of the reference
game. The independent starter passed a desktop all-target check. The 98-line `first_game`
example opened a native window and exited successfully on close.

The shared viewport completed its two-window DX12 smoke on a GeForce RTX 4090. At 144 Hz, it
recorded 286 retained viewport submissions over 2.015 seconds (141.9 FPS) and zero Inspector
submissions during the sample. Nara's steady-state counters recorded zero new textures, buffers,
and texture copies. Resize, paused refresh, and shared-queue completion passed. This run used
the development profile and application counters. The Phase 2 PIX and manual display results
above describe the earlier build.

GitHub-hosted CI passed all seven jobs at `85dad83` in 3 minutes 35 seconds from workflow creation
to the last job completion. The workflow used Windows and Ubuntu runners without a Cargo cache.
The [Phase 3B run](https://github.com/Latias94/nara/actions/runs/45775718470) includes the restored
all-target workspace checks and Linux gamepad build coverage.

### Phase 3C — Replace the hosted renderer with direct passes

Use one `Renderer` for swapchain attachments and leased offscreen images. Retire the old GPU
host, policy, program, and graph. Draw ordered sprite and tilemap views, then load the same color
attachment for the HUD. Let the editor install an overlay after the HUD through `RenderPass`.
Keep the fixed-resolution canvas path, dirty tile chunks, custom materials, frame uploads, and
the shared-queue texture lease. Publish picking and HUD geometry after the matching surface
image presents.

The exit gate is at most 28,000 Rust lines in `nara_render` including its tests and examples.
Run the desktop and headless Night Relay, the 98-line `first_game`, and the two-window shared
viewport on Windows. Verify warmed-up allocation and texture copies with the [shared viewport
procedure](../../examples/shared-viewport/README.md). Verify resize, paused refresh, and GPU
completion. Run the locked workspace checks and hosted CI.

### Phase 3C source and verification

| Scope | `4293f60` | `56c9c7f` |
| --- | ---: | ---: |
| Project Rust lines, including tests and examples | 144,099 | 85,261 |
| `nara_render`, including tests and examples | 79,204 | 20,407 |
| `nara_render/src` | 76,796 | 18,530 |
| `nara_render/src/hud` | 8,425 | 1,239 |

On Windows 11 with Rust 1.95.0, the locked all-feature, all-target workspace check passed without
compiler warnings. All 623 workspace tests, eight DX12 probes, seven Vulkan renderer probes,
four reference-game tests, and the Wasm core check passed. The GPU readbacks covered scene and
HUD composition, BGRA direct and RGBA leased targets, editor overlay ordering, fallback glyphs,
incremental glyph and tile updates, and reuse after the producer and sampler both release a texture.

Night Relay presented its first 1152 × 768 frame with 110 HUD glyphs on DX12 and Vulkan. The
headless replay finished eight rounds over 9,320 fixed ticks. The 98-line `first_game` opened a
native window and exited on close. The clear example also presented its first frame.

The shared viewport development build passed on DX12 with an RTX 4090 and a 144 Hz display at
150% scale. In 2.007 seconds it submitted 286 viewport frames at 142.5 FPS, with zero Inspector
submissions and zero new Nara textures or buffers. Resize, one paused refresh, and shared-queue
completion passed. A separate 12-present PIX capture on the same build found zero in-frame GPU
resource creations and zero texture copies in the application commands. Native macOS and Linux
desktop presentation remain separate platform qualifications.

The [hosted CI run](https://github.com/Latias94/nara/actions/runs/45792564236) passed all seven
jobs, including the offscreen WGPU probes on Mesa software Vulkan. The workflow took 12 minutes
24 seconds including runner queues. The longest job ran for 3 minutes 26 seconds.

## Phase 4 — Deliver the desktop editor workflow

**Entry.** Phase 3C passes and RFC-3 defines the editor and supervised Play behavior.

- Replace the former Open-GPUI UI packages with unstyled `gpui_base` controls. Keep the retained
  native docking adapter and its shared `dockspace` session. Keep widget behavior, document state,
  and appearance independently owned.
- Implement synchronous `EditorSession`, multi-select and mixed values, merged gesture Undo, typed
  drafts, registry, picking, and Gizmos in `nara_editor_core`. Integrate project builds, Schema
  refresh, external Play, and streamed Console output using `nara_project`.
- Implement Project Manager, Hierarchy, Inspector, Scene View, Asset Browser, Console, and toolbar
  in the Design Kit shell. The Dialogue Graph remains a follow-up that can use the same document
  and Undo path after its GPUI integration migrates to `gpui_base`.

**Exit.** In the real reference game, drag an asset into the scene, edit multiple entities and a
Rust component, drag a Gizmo and undo or redo it, float the Inspector onto a second display, name
an entity through CJK IME, save, Play and observe the change, then Stop with no surviving game
process. Pass `nara_editor_core` headless tests and verify its UI-framework-free dependency graph.

### Phase 4 source and verification

| Scope | Phase 4 entry | Phase 4 checkout |
| --- | ---: | ---: |
| Nara engine workspace packages | 18 | 19 |
| Nara native editor workspace packages | — | 2 |
| Nara project Rust lines | 85,329 | 97,786 |
| Open-GPUI workspace packages | 24 | 13 |
| Open-GPUI library crates under `crates/` | 18 | 6 |
| Open-GPUI project Rust lines | 668,467 | 493,711 |
| Open-GPUI fixture Rust lines | 10,496 | 9,522 |
| `gpui_base` Rust lines | — | 4,709 |

The entry revisions are Nara `d247193` and Open-GPUI `48db6cd19f6`. The editor adds 4,663 Rust
lines in Core, 1,111 in Gizmo, 1,186 in Viewport, and 5,638 in the shell, including tests.

Open-GPUI merged the `3480cc0fafa` native fixes in `2c8c63e231e` and retained the docking
adapter with `dockspace` pinned to `129e802abc516fe6aa24075f44aa9323a13ff04b`. The engine,
native editor, reference game, shared viewport, and Open-GPUI use WGPU 30.0.0 at
`cddb2f5d80dc0009b2ef6767635140cacf90a007`. The boundary check keeps the editor core free
of GPUI, WGPU, Winit, and dockspace, and keeps runtime and game graphs free of the editor.

Windows 11 with Rust 1.95.0 passed the locked all-feature, all-target checks for the Nara
engine, Nara editor, and Open-GPUI workspaces without compiler warnings. The Nara engine
workspace passed 651 tests, with 34 ignored in that invocation. The editor passed all 15 tests
including the native WGPU texture identity, resize, queue completion, and warm resource-reuse
probe. Both overlay GPU tests passed on DX12 and Vulkan, including cache clearing and rebuilding
after a simulated device-loss condition. The six reference-game tests and Wasm core build passed. Open-GPUI
passed 443 base-control, docking, macro, example, and repository-tool tests. Its native and
recovery smokes passed, and its real HWND placement test passed both directions between 125%
and 150% displays, retiring three native generations in each direction. All three independent
consumers compiled, and the public Vulkan consumer passed three native surface lifetime tests.
The Phase 4 results here are local checks.

Night Relay's native editor smoke rendered 20 authored sprites, refreshed its Rust Schema,
edited Shield charges, and checked Undo, Redo, save, reopen, and PNG placement. The native
game reported the edited 4-shield value, acknowledged Pause, Step and Resume, and completed
Stop with its process reaped and both editor and source scenes intact. The smoke also floated
the Inspector and round-tripped its layout. On the interactive desktop a Gizmo drag and
single Undo, asset drag, two-entity size edit and Undo, sRGB edit and Undo, cross-display
Inspector actions, and Windows Pinyin candidate selection and save were exercised on temporary
project copies. Controlled HWND placement covers mixed-DPI geometry. The system-pointer
capture scenario suite and native macOS and Linux editor sessions remain separate qualifications.

On the RTX 4090 using DX12, the editor reused its imported image over 60 requested frames
after resize with zero Nara texture or buffer creations, stayed idle, and presented one
requested refresh. The separate two-window shared viewport submitted 121 retained viewport
frames at 60.2 FPS on the current 60 Hz display, with zero Inspector submissions or Nara
texture and buffer creations. Resize, paused refresh, and shared-queue completion passed.
PIX captured 12 warmed-up shared-viewport presents with zero application texture copies
and zero in-frame native resource creations. The editor's WGPU test verifies that GPUI imports the
original Nara texture, and its native smoke measures Nara's allocations.
[Native editor verification](../guides/native-editor.md)

The Phase 4 closeout protected unapplied Inspector drafts at close, required a pane in each
restored peer window, and made a multi-selection transform one undoable gesture. Snapshot Play
requires project opt-in. Night Relay repeated Schema refresh, layout restoration, and supervised
snapshot Play with the modified scene. The generated starter remained running past the former
30-second handshake deadline and stopped under process supervision. The Windows editor tests
exercise close prompts, Inspector drafts, and failed saves through the GPUI test platform.

Viewport counters now update independently of workspace notifications. The single-window
`--capture-frames` mode submitted 60 Nara frames with zero new textures or buffers on the RTX 4090
with DX12. A separate PIX capture of 12 warmed editor frames recorded zero application texture
copies and zero in-frame native resource creations.
[Capture and Play instructions](../guides/native-editor.md)

## Phase 5 — Cut over formats and qualify delivery

**Entry.** Phase 4 passes and RFC-4 defines Schema, compact authoring formats, and the cooked layout.

- Implement derived Schema, packed fields, `FieldPath`, UUID sidecars, compact RON, nested prefab
  overrides, and unknown-component round trips. Cook the dependency closure into `.nscn` and `.npak`.
  Move the `reference-game` scene and `nara_project` starter onto the final format at the cutover.
- Qualify data hot reload and measure edit-to-result latency. Integrate retained `gpui-fast` layout,
  read tracking, and frame reuse so texture updates can redraw without relaying out static panels.
- Export the reference game as an executable with cooked assets and verify an independent launch.

**Exit.** A comparable tilemap scene is at least 10 times smaller than v0 and cooked loading takes
under 2 ms. The editor UI thread takes under 0.5 ms per frame with static panels and a 120 FPS
viewport. The exported game runs on a clean machine. Aim for 120,000–180,000 lines of Nara source
with the final workspace boundaries in place. Open-GPUI retains native desktop platform services,
AccessKit, and docking. Its measured source count below exceeds the original 120,000–160,000-line
estimate.

### Phase 5A verification

- **Tile data size.** The [`nara_scene` authoring gate](../../crates/nara_scene/tests/authoring.rs)
  writes 10,000 `PackedU16` cells with repeating values `0..31`. The complete compact RON document
  is 27,155 bytes. The equivalent cell array alone takes 436,872 bytes with v0-style pretty JSON
  and per-cell `u32` tags, a 16.09× reduction. The historical `meadow.scene.json` file at
  `legacy/v0-imgui-reference` is 35,792 bytes and does not carry that tile grid. The test compares
  the same 10,000 cell values and checks exact decode and stable reserialization.
- **Night Relay on Windows.** The headless replay completed eight rounds across 9,320 fixed ticks.
  Each round kept 28 wall contacts and exercised shield loss, restart, and escape. Desktop
  first-present reported a 1152 × 768 frame with 110 HUD glyphs. The authored scene keeps all
  21 entity UUIDs; three of the entities share one prefab with sparse local overrides.
- **Native editor on Windows.** `--verify` rendered the 20 authored sprites, edited and reopened
  a scene, reused its viewport texture across 60 frames, and moved the Inspector to a peer window.
  The supervised game saw the edited four-shield snapshot and acknowledged Pause, Step, and
  Resume. Stop reaped the game, and the original scene bytes stayed unchanged. The separate
  60-frame capture recorded zero new textures or buffers on the RTX 4090 DX12 adapter.
- **Editor I/O at the 5A cut.** Asset discovery and confirmed prefab publication performed disk
  work on the UI thread. Phase 5B moves discovery and reload preparation to a background job and
  checks the active document revision before publishing. Explicit prefab publication still runs
  in the editor transaction that updates the document and its history.

### Phase 5B verification

- **Cooked loading.** On an Intel Core i9-13900KF running Windows, Rust 1.95.0 release
  `cooked_scene_benchmark` parsed a 132,161-byte NSCN and instantiated 1,000 entities with
  10,000 packed `u16` cells in **0.488 ms p50 / 0.579 ms p95** (101 timed runs). Each run
  inserted into a fresh Bevy world and verified the packed cell checksum. Timing starts from
  in-memory NSCN bytes and excludes the asset archive read and one-time native registry setup.
- **Incremental Cook.** Night Relay's entry produced four assets in a 2,519-byte archive. Two
  runs on the same source cut went from four misses to four hits and produced identical archive
  bytes. A prefab supplies the flattened instances, and the archive carries their used image
  plus the gate material and its shader.
- **Native hot reload.** On the same Windows host, the editor and supervised Night Relay
  alternated real source edits in disposable project copies, with 20 samples per input and per
  process. Timing starts just before the save operation and ends at the matching accepted
  viewport frame or receipt of the game's matching presentation record. The editor also resolved
  a PNG after moving it together with its sidecar. Play started from a four-shield editor
  snapshot and exited on control-pipe EOF.

| Changed source | Editor p50 / p95 (ms) | Dev Play p50 / p95 (ms) |
| --- | ---: | ---: |
| PNG texture | 112.350 / 123.218 | 32.354 / 33.123 |
| Scene | 113.786 / 128.825 | 31.956 / 33.431 |
| Prefab | 120.986 / 131.517 | 32.440 / 33.024 |
| Material | 113.824 / 124.082 | 32.411 / 32.706 |
| WGSL shader | 110.687 / 123.817 | 32.368 / 32.768 |

The final Cargo-built binaries also passed all five reload cases. During a concurrent Starter
build, per-case p95 ranged from 136.688 to 172.667 ms in the editor and 36.203 to 63.312 ms in Play.
After the review fixes, both native probes passed all five cases again at 30 Hz with 20 samples
per case. Per-case p95 ranged from 144.136 to 154.510 ms in the editor and from 99.231 to
99.547 ms in Play. Test coverage includes same-ID moves across separate source and sidecar
events, recovery after a Windows sharing violation, and asset directory replacement.
A follow-up Windows test held a newly created asset directory under an exclusive share lock.
After release, the queued mount retry attached the watch and observed a new source write.
The native editor also presented all five kinds of hot reload with five samples each and
resolved the texture under the same asset ID after a move.

- **Standalone Export on Windows.** A fresh trusted export produced a 20,063,744-byte executable
  and the 2,519-byte archive. A copy containing only those two files ran from a new directory
  outside the checkout with a system-only `PATH` and no Cargo, Rustup, or Nara environment
  overrides. Both `--verify-first-present` and `--verify-gameplay` exited successfully. The
  1152 × 768 window presented 110 HUD glyphs, then presented the updated HUD after collecting a
  power cell. The shipping dependency graph excludes the editor, Open-GPUI, RON, PNG decoding,
  and file watching. The review rebuild repeated both clean-directory checks with the same
  file sizes and four Cook cache hits.
- **Editor regression on Windows.** The final editor and development game passed `--verify`.
  It reopened the edited scene, preserved Undo and Redo, retained 60 viewport frames with zero
  new textures or buffers, floated the Inspector, and drove the four-shield Play snapshot
  through Pause, one fixed Step, Resume, and contained Stop.
- **Regression suites.** The engine passed 509 tests with five configured skips. Night Relay
  passed all 12 tests and the eight-round fixed-step replay. The root, editor, and shared viewport
  all-target checks passed on Windows, as did the Wasm core check and the dependency boundary audit.

### Phase 5C verification

Windows 11 release measurements used Rust 1.95.0, an Intel Core i9-13900KF, and an RTX 4090
with DX12. The editor window was 1460 × 940 logical pixels at 150% scale. The original
144 Hz run submitted about 143 viewport and GPUI frames per second with AccessKit active.
Static panels recorded 0.303 ms p50 / 0.412 ms p95 for GPUI draw and platform submission.
Publishing Console status on each frame raised those values to 1.746 / 1.968 ms. These
measurements excluded the synchronous Nara viewport callback.

The review follow-up pairs each viewport callback with its native GPUI submission. Combined
time sums the callback, accepted GPUI draw, and synchronous platform submission for each
sample, including platform wait. Idle time and other event dispatch are outside the sample.
Each case requested 240 viewport frames after warmup. The active display was 30 Hz in this
session, and both the viewport and GPUI submitted about 30 frames per second.

| AccessKit | GPUI view retention | Workload | GPUI draw + submit p50 / p95 (ms) | Viewport callback p50 / p95 (ms) | Combined p50 / p95 (ms) |
| --- | --- | --- | ---: | ---: | ---: |
| Active | Enabled | Static panels | 0.345 / 0.435 | 0.337 / 0.419 | 0.686 / 0.848 |
| Active | Disabled | Static panels | 0.341 / 0.429 | 0.335 / 0.402 | 0.683 / 0.836 |
| Disabled | Enabled | Static panels | 0.341 / 0.408 | 0.334 / 0.404 | 0.678 / 0.805 |
| Disabled | Disabled | Static panels | 0.339 / 0.393 | 0.337 / 0.428 | 0.679 / 0.808 |
| Active | Enabled | Console status | 1.970 / 2.171 | 0.342 / 0.387 | 2.322 / 2.536 |
| Active | Disabled | Console status | 2.053 / 2.333 | 0.333 / 0.405 | 2.398 / 2.665 |
| Disabled | Enabled | Console status | 1.804 / 2.095 | 0.337 / 0.428 | 2.146 / 2.468 |
| Disabled | Disabled | Console status | 1.890 / 2.128 | 0.333 / 0.394 | 2.230 / 2.522 |

All four initial review probes completed and exited cleanly. Static panels issued zero GPUI
draws and used `request_retained_presentation()` with either setting of `GPUI_VIEW_RETENTION`.
Console status triggered 241 GPUI draws for 240 updates in each run. With AccessKit disabled,
enabling view retention reduced the measured Console p95 in this comparison. The combined
static-panel median was above 0.5 ms in every configuration. The full UI-thread target at
120 FPS remains unverified.

The final Windows rerun used a 60 Hz display and measured about 30–60 submissions per second.
In each of the four accepted configurations, 240 static frames produced 240 retained-only
submissions and zero GPUI draws. The 240 Console status updates produced 240 draws and
240 submissions. The probe now requires viewport callback timing for every GPUI submission.
Combined static work ranged from **0.637 to 0.679 ms p50** and **0.799 to 1.057 ms p95**.
The probe rejected four attempts with unexpected static draws or incomplete draw-to-submission
pairing before the accepted runs.

AccessKit permits replay of eligible unclipped roots. It falls back to full draws for a dirty
splice or when accessibility capture owns a subtree clip, including the clipped Dockspace
path in the editor. The retained/full-redraw tests compare paint, hitboxes, input, focus,
and the accepted accessibility tree. They also exercise clean subtree replay, dirty-leaf
splicing, font registration during a splice, group hover, and element-state retirement.
Follow-up tests cover pointer exit during deferred frame preparation and discard, and retained
list queries before the first layout and after remeasurement.
Redrawing after a pointer exit preserves the exit until a new pointer event arrives.
Explicit `Window::draw` rebuilds the root, preserving Dockspace's frame-local publications
and direct consumers' drawing callbacks. A release shutdown regression also verified that
closing the last window during critical cleanup completes the original quit generation.

The Windows review suites for Open-GPUI Core, Dockspace, and WGPU passed all 2,854 tests.
The Windows platform package passed all 328 enabled tests with leak detection, with 12 native
tests configured to run separately. The native accessibility inspection test drives paint
callbacks for the observed HWND and checks the tree, draws, and submissions.
Three native DX12 probes covered the owned host, deferred external delivery, and owned logical-root
close. The Apple Silicon cross-check compiled all platform targets with all features. Nara's editor
and viewport suite passed all 51 ordinary tests and the separate DX12 allocation reuse test
after warmup and resize.
The standalone 60-frame editor capture recorded 60 Nara renders, 61 GPUI presents, and zero new
textures or buffers.
The final native editor smoke edited and reopened Night Relay, floated the Inspector, and
reaped the game after Pause, one Step, and Resume with an edited four-shield snapshot.
The separate two-window shared-viewport smoke submitted 287 retained frames at 143.1 FPS,
with zero Inspector submissions and zero new textures or buffers during steady state. The
review rerun submitted 60 retained frames at 29.9 FPS on the 30 Hz display with the same
steady-state submission and allocation invariants.
The locked all-feature, all-target checks completed without compiler warnings for both root
workspaces, the Nara editor workspace, Night Relay, and the shared viewport. The portable Nara
runtime core and the Open-GPUI core passed their `wasm32-unknown-unknown` checks. Every resolved
`wgpu` entry across the two repositories uses 30.0.0 at
`cddb2f5d80dc0009b2ef6767635140cacf90a007`.

#### Maintained Rust source

The Phase 1 counting rules include project tests and examples and count fixture Rust separately.

| Repository | Workspace packages | Packages under `crates/` | Project Rust lines | Fixture Rust lines |
| --- | ---: | ---: | ---: | ---: |
| Nara | 39 → 19 | 37 → 18 | 1,238,943 → 122,018 | 196,631 → 0 |
| Open-GPUI | 47 → 13 | 38 → 6 | 1,051,969 → 501,583 | 12,227 → 9,527 |

Nara's largest crate is `nara_render` at 20,640 lines. The root facade has 321 lines, including its
104-line library entry point. The project total includes 12,078 lines in the separate editor
workspace.

Open-GPUI keeps 273,482 lines in `gpui`, 125,391 in `gpui_platform`, 52,471 in `gpui_docking`,
21,175 in `gpui_wgpu`, 5,414 in `gpui_base`, and 3,763 in `gpui_macros`, including their tests.
These packages retain native windowing, input, focus, accessibility, and Dockspace integration.

#### Hosted CI

Nara passed all seven jobs on GitHub-hosted Windows and Ubuntu before and after the review.
The review run at `16111ff` took 22 minutes 30 seconds from creation through completion,
including runner queue time. Its longest job was Windows core engine tests at 4 minutes
41 seconds. The previous run at `5041f54` took 11 minutes 16 seconds, and its longest job took
4 minutes 43 seconds. The workflow has no repository-level Cargo cache.
[Review CI](https://github.com/Latias94/nara/actions/runs/46039412516) ·
[Earlier CI](https://github.com/Latias94/nara/actions/runs/45933417713)

Open-GPUI's pre-review Verify run passed all 12 jobs on GitHub-hosted Windows, Linux, and
macOS, including native Windows and GPU host jobs. Workflow wall time was 67 minutes
7 seconds, including queue time. The Linux Verify job took 44 minutes 16 seconds. The Windows
consumer and workspace jobs restored Cargo caches, while the Windows Rust 1.95 docking and
tooling job had a cache miss. These workflow and job times include setup and tests.
[Earlier Verify](https://github.com/Latias94/open-gpui/actions/runs/46026905673) ·
[Review Verify](https://github.com/Latias94/open-gpui/actions/runs/46044324386)

## Post-v2 runtime verification

### Night Relay UI and runtime stabilization

The focused Windows 11 suite passed 722 tests on Rust 1.95.0, with 45 tests skipped in the
default run. It covers asset loading, input capture, UI focus, scrolling and text composition,
property and sprite animation, scene loading, 2D platformer collision, and desktop presentation.
Five native Win32 probes passed for window-mode changes, minimize and restore, IME, and posted
key releases. Six offscreen post-process probes passed on each of DX12 and Vulkan. They cover
finite HDR compositing, readback pixels, and steady-state allocation reuse.

The workspace check with all features and targets, the Wasm `runtime-core` check, the independent
editor workspace check, and the dependency boundary check passed. `platformer_demo --verify`
presented at 960 × 600 and verified slope traversal and one-way landing.

Night Relay keeps its font asset IDs and bundles 79,212 bytes of Noto CJK subsets, plus their
license. The callsign probes exercise those glyphs through source loading and cooked font entries.
[Font coverage and provenance](../../reference-game/README.md#callsign-font-provenance)

The Windows standalone export contains a 24,464,896-byte executable and a 146,774-byte archive
with 14 assets. On an RTX 4090, the executable ran from clean directories with a system-only
`PATH` on DX12 and Vulkan. The title-to-campaign probe applied and reopened non-default settings,
including disabled Bloom, verified IME commit and cancellation, and passed eight consecutive
3840 × 2160 presentations with zero new Nara textures or buffers on each backend. Those frames
issued 33 buffer writes. The DX12 campaign probe also exercised device audio and completed both
sectors with 101 steady presentations that created zero textures and buffers. All 36 reference-game
tests passed with the desktop feature enabled.

### Application and shared 3D spatial foundation

Plugin groups support ordered replacement, disabling, and relative insertion within nested
groups. Desktop defaults allow the built-in UI plugin to be disabled. App-owned message queues
advance during frame cleanup, and game states transition before simulation in normal and exact
frames. The opt-in 3D spatial pass shares the 2D hierarchy algorithm and updates only affected
branches. The 3D Schema path supports transformed bounds, matrix and rotation values, and cooked
property animation. Property animation archives now require NPAN version 2.

The combined foundation suite passed 173 tests and skipped three. A follow-up scene run passed
50 tests and skipped one after exercising strict mixed-dimension scheduling, code-first animation,
and a cubic quaternion curve through a zero of its component polynomial. The Schema diagnostic
fixtures, workspace build, Wasm `runtime-core,scene-3d` build, independent editor build, dependency
boundary check, and all 36 reference-game desktop tests passed on Windows.

### Shared render core and overlay presentation

`nara_render_core` owns the view protocol, GPU resources, and render graph. `nara_render_2d`
uses that graph for scene drawing and compositing. Its multi-target entry point submits ordered
image and window destinations together, shares compatible scratch attachments between targets,
and exposes produced textures to declared consumers. The view packet carries both affine 2D
and reverse-Z 3D projections.

The game HUD and editor gizmos register through the common overlay API. The HUD publishes its
own input geometry and presentation evidence after swapchain presentation. A surface retry
invalidates geometry while retaining text focus and preedit. A presented frame without a HUD
withdraws its input ownership.

On Windows, the rendering and facade suite passed 348 tests. DX12 and Vulkan each passed 22
native probes, including a same-submission image-to-window sample, zero warmed-up texture and
buffer creations, scene texture retirement, HUD pixel readback, and editor gizmos. The desktop
reference-game suite passed 36 tests, and the independent editor workspace compiled with all
features and targets. The shared-viewport example, Wasm `runtime-core,scene-3d` check, and
dependency boundaries also passed. `platformer_demo --verify` presented at 960 × 600 and
confirmed slope traversal and one-way landing.

A fresh standalone Night Relay export produced a 24,712,704-byte executable and a 146,775-byte
archive with 14 assets. `--verify-r3` ran from a separate working directory with a system-only
`PATH` on both DX12 and Vulkan. Both runs passed the settings, IME, and campaign checks and drew
eight consecutive 3840 × 2160 presentations with zero new textures or buffers.

The native editor rendered the reference scene, round-tripped a Schema edit and docking layout,
and reused the viewport across 60 retained frames with zero new textures or buffers. The external
game started with the edited shield count and acknowledged Pause, Step, Resume, and Stop.

### Asset products and importer adapters

NPAK v2 and NSCN v3 carry exact product references. Authoring and Postcard preserve the source
and auxiliary UUIDs. Existing NPAK and NSCN archives require a new Cook. Source importers register
by the sidecar's importer ID. Cook caches the full bundle atomically and follows each product's
dependencies. Development mounts can use the same adapters and refresh a product in its existing
typed handle. The runtime loaders consume format-independent mesh, material, skeleton, and model
data.

The asset, Schema, scene, and delivery suites passed 365 tests and skipped three. The final 3D
codec and custom importer rerun passed 14 tests, including both index widths and a scene that
references an auxiliary mesh. The workspace, Wasm core, independent editor, and dependency checks
passed, as did all 36 Night Relay desktop tests. A fresh export produced a 14-entry, 147,058-byte
NPAK v2 archive. The standalone game passed `--verify-r3` on DX12 and Vulkan with eight consecutive
3840 × 2160 frames with zero new textures or buffers in each run.

### 3D views and shared HDR

The desktop host orders reverse-Z 3D and orthographic 2D views in one raster. Camera extents
and the game-owned `RenderImageTargets` table are captured together. Image producers and
consumers submit together, and presentation hooks observe the matching window packet. The
`nara_render_3d` pass draws metallic-roughness materials, animated joint palettes, sky and
indirect light, and one three-cascade directional shadow per view. Both renderers use the
shared HDR composite. Existing 2D scenes keep their default color and bloom response.

On Windows, the combined facade and renderer suite passed 169 DX12 tests. The 18 Vulkan GPU
fixtures passed. `pbr_demo` presented a native desktop frame on both backends. Its 256 × 144
offscreen run on the GeForce RTX 4090 read a PBR foreground, a procedural sky, and a 2D sprite
from the same image. Disabling the shadow light brightened 1,226 pixels by at least five codes
in red and green on both backends. Eight consecutive warmed frames created zero textures and
zero buffers on each backend. The DX12 offscreen run also passed with the 3D-only feature set.
`platformer_demo --verify` presented at 960 × 600 and completed the slope and one-way checks.
The dependency boundary check passed.

### Animation blending, 2D lighting, and cooked model playback

Property animation blends samples by resolved entity, component, and field path before
committing writes. Cross-fades use the player's clock and hold their progress while a contributing
clip is unavailable. `MeshSkin3d` derives a mesh-local palette from completed joint transforms.
2D point lights and bounded rectangular blockers affect each view's transparent sprite and tile
layer before the shared composite. Persistent tile geometry uses world space and is shared across
views. Camera motion alone issues no buffer writes for stock tile views on DX12 and Vulkan with
WGPU immediate data enabled. Other devices can upload one view uniform without rewriting the
tile instances.

The combined DX12 rendering, scene, and animation run passed 229 tests. The Vulkan GPU run
passed 20 tests, and the Night Relay desktop feature suite passed 36. The lighting pixel probe
verified occlusion and steady resource reuse. A project importer cooked seven products
into a 1,473-byte NPAK archive. The runtime loaded the model, mesh, material, image, skeleton,
and both NPAN clips from that archive. DX12 and Vulkan each passed the cross-fade pose,
GPU skinning, 2D sprite, and shadow readback checks, with 272 shadowed pixels and eight steady
frames with zero new textures and buffers.

The mixed tile and sprite probe passed after splitting consecutive draws by immediate-data
layout. A fresh Night Relay export produced a 25,260,032-byte game and a 147,061-byte
14-entry archive. DX12 and Vulkan passed `--verify-r3` from a separate working directory
with a system-only `PATH`. Each backend presented eight consecutive 3840 × 2160 frames
without new textures or buffers.

### Fixed simulation, streamed audio, and runtime tools

Rapier 0.33.0 serves both physics dimensions. 3D adds body lifecycle, collider families, queries,
character sweeps, joints, and CCD. 2D adds joints, CCD, and moving-platform carry. Both publish
into one collision message queue in fixed-step order. The capsule landing regression crosses a
floor and a wall in one sweep. Its contact nudge scales with the sweep margin to avoid a shallow
recast that lifts the capsule off the floor.

3D audio uses the listener's world pose and orientation. Ogg Vorbis and Opus streams use a bounded
decode buffer, loop regions with an optional intro, and mixer-owned BGM crossfades. Opus shares the
Symphonia packet decoder interface with Vorbis. On the Windows default device, streamed Opus produced
nonzero bus output, held its cursor during a bus pause, and advanced after resume. Night Relay routes
menu sounds on a separate bus so the pause menu can play cues while flight audio is suspended.

Scene preloads report asset progress before instantiation and recheck mount, scene revision, and
residency when activated. The game can add an instance or replace the main scene. Fixed input replay
records resolved actions and checks a game-supplied state digest per tick. Optional tracing spans
cover frame, stage, and system work. The renderer exposes delayed GPU timestamps by frame identity.
Debug Draw queues world-space lines for either dimension and can visualize committed colliders,
merged tile boxes, lights, rays, and reverse-Z frusta.

On Windows, the focused physics, audio, preload, and replay run passed 152 tests. The Night Relay
suite passed 36 tests. The all-feature workspace and standalone lockfile resolution, dependency
boundaries, and Wasm core checks passed. DX12 and Vulkan each passed 26 native render probes,
including the debug overlay pixel and timestamp readback checks. The release PBR demo passed the
cooked model and native first-present checks on both backends. The rebuilt platformer presented at
960 × 600 after passing the slope and one-way landing checks.

The release stress scene rendered 578 mesh instances and 577 sprites at 1920 × 1080 on a GeForce
RTX 4090. After eight warm-up frames, all 120 samples on each backend created zero textures and
buffers. CPU timings include the runtime update and submission. GPU timings cover the submitted
render work and exclude presentation.

| Backend | CPU p50 / p99 | GPU p50 / p99 |
| --- | ---: | ---: |
| DX12 | 1.666 / 2.250 ms | 0.189 / 0.191 ms |
| Vulkan | 1.601 / 2.400 ms | 0.194 / 0.196 ms |

The fresh Night Relay export passed the release game-flow probe on DX12 and Vulkan from a
separate working directory with a system-only `PATH`. The probe checked paused gameplay and audio,
an active menu bus, resuming on the rebound key, and reload of the saved menu volume. Both backends
presented eight consecutive 3840 × 2160 frames with zero new textures and buffers. The executable
was 25,377,280 bytes and its 14-entry archive was 147,058 bytes.

### Platform qualification and external adapters

All 27 Nara packages and their local lock entries resolve to 0.1.0. The four Nara lockfiles and
the companion Open-GPUI lockfile use one WGPU package identity at the accepted revision. The
dependency and source boundary check passed. Rustdoc built the facade and seven runtime crates
with all features and broken links treated as errors. `docs/` contains 14 active Markdown documents.

The external UI contract fixture uses only the public facade. It replaces the built-in UI
plugin, registers an overlay with no cameras, and verifies draw order by reading the composited
pixels. A deliberately rejected first frame leaves the scene action, cursor, and IME state
untouched. After a native present, the fixture publishes geometry and window controls, consumes
the pointer action, and passes an unrelated key to the game. DX12, Vulkan, and WSL2 software
Vulkan under Xvfb passed.

The PBR fixture's source adapter drove both Cook and Export through the public project API.
Its Windows export contains a 13,974,016-byte runtime executable and a seven-product, 1,473-byte
archive. From a separate working directory with a system-only `PATH`, DX12 and Vulkan each loaded
the mesh, material, texture, skeleton, and two clips and passed PBR, shadow, and skinned animation
readbacks. Each backend then rendered eight frames with zero new textures and buffers. The archive
matched the standalone Cook output byte for byte.

Ubuntu 26.04 under WSL2 passed the locked all-feature, all-target workspace check with the ALSA
and libudev build dependencies. Its software Vulkan adapter, llvmpipe, verified the mixed cooked
scene with 273 shadowed pixels and eight consecutive frames without GPU buffer or texture creation.
A WSLg window reached its first presentation. The focused headless test run passed 150 tests
with one ignored test. A local workspace check completed in 218 seconds using the existing
target directory.

The `wasm32-unknown-unknown` core check passed with and without input, replay, and profiling.
An Apple Silicon cross-check passed for the 3D scene facade, CoreAudio bindings, and Gilrs
using BLAKE3's pure Rust configuration. The full PBR cross-check requires a macOS C toolchain
for Zstd and is covered by the macOS workspace job once that job runs.

The later [release qualification](#v010-api-and-feature-profiles) records the external
integrations and the current platform status.

### Dimension-independent rendering and desktop presentation

`nara_render_core` owns view merging, the WGPU renderer, desktop presentation, and debug drawing.
The camera plugins contribute their own views. The registered 2D pass prepares sprite batches
and lighting, requests optional immediates, and draws in camera order with the 3D pass. Both
dimensions share one texture cache for scene attachments, pass scratch textures, and image outputs.
The idle budget defaults to 512 MiB and accounts for format blocks, mips, layers, and samples.

Screen overlays run after compositing. View overlays run on the same encoder before compositing
and can load the 3D camera's read-only reverse-Z depth. Native presentation adopts late passes,
publishes world instance counts from the submitted frame, and preserves the game's cursor options
when UI supplies a fallback or override. A failed frame discards its leases and unpublished results.

On Windows, the locked all-feature workspace suite passed 1,100 tests. DX12 and Vulkan each passed
37 native tests, including repeated scene retirement, camera-pan buffer reuse, multi-target
sampling, late registration, and shared-pool backpressure. The pure WGPU and pure 3D desktop
examples compiled with their minimal feature sets. Both backends presented the clear window and
the external UI overlay. The pure and mixed cooked PBR readbacks both exercised the view depth
overlay and finished eight consecutive frames without GPU texture or buffer creation. Night
Relay passed 36 tests. The editor and shared-viewport workspaces passed their locked all-target
checks. On DX12, shared-viewport presented 121 retained frames in two seconds with zero new
Nara textures or buffers, then passed resize and paused refresh. The Wasm runtime and dependency
boundary checks passed.

### Multi-file imports and runtime corrections

Source adapters can register discovery suffixes and read companions relative to the asset root.
The NIC2 cache verifies the observed path, UUID, sidecar hash, and content hash before reusing
the bundle. Path-independent adapters retain cache hits when the source and sidecar move
together. Development product lookup and Cook use the imported kind and report import failures.
Cook checks every cooked payload kind, scene and model product links, and the skin indices used
with each skeleton. The archive reader verifies Zstd framing and declared size before allocation.

Paused frames defer state transitions. Serial apps run state hooks in the serial executor, and
systems in `FrameCleanupSet::Prepare` run before message rotation. Fixed input replay consumes
each frame's edges once and checks active keys before playback. Dynamic geometry encoding follows
the native Ray3d and Aabb3d invariants. Two rotation layers keep spherical interpolation, while
larger blends align quaternion hemispheres and normalize once. Vorbis loop seeks decode a bounded
preroll. CCD and moving-platform support follow the current body and contact, and Night Relay stops
flight voices when returning to the title screen.

On Windows, the locked all-feature workspace run passed 1,124 tests. DX12 and Vulkan each passed
37 native probes. The mixed cooked PBR example verified 272 shadowed pixels and eight steady
frames without new GPU textures or buffers on both backends. Both the ordinary and mirrored skin
palettes read back the same normal pixel, `[0, 165, 165, 255]`. Night Relay passed 37 tests,
including the title-screen audio regression. Its development desktop game-flow probe passed on
DX12 and Vulkan at 3840 × 2160, with eight consecutive frames creating zero GPU textures or
buffers on each backend. The cooked-only Night Relay build, editor and shared-viewport checks,
Wasm core, and dependency boundaries also passed.

### Baozi model import and standalone delivery

The optional `nara_project/baozi-importer` feature supplies the Baozi adapter to project discovery,
Cook, and Export. GLB, glTF, OBJ, STL, and PLY produce typed cooked model products. Companions
are opened from the registered asset root, with fingerprints taken from the bytes the adapter
consumes. The development watcher revalidates resident imports and retains their handles and
last usable values across a failed reload. NMDL v2 records node UUIDs and the node bound to each
skin palette slot. Cook NMDL v1 assets again before using this runtime.

The Windows delivery gate covered changes to a glTF buffer, an MTL file, and both external
albedo images. Each edit caused one NIC2 miss out of five model imports. The native watcher
also refreshed the published products after the same edits and recovered from an invalid OBJ
texture using its original handle. A warm CLI Cook hit all five imports and produced a 27-product,
6,982-byte archive. Its SHA-256 matched the independently exported `game.npak`. The standalone
runtime dependency graph excluded source model parsers and project tooling. A binary scan found
no Baozi markers in the exported executable.

From an empty working directory with a system-only `PATH`, the exported game read back 1,190
covered pixels for every format on DX12 and Vulkan. The GLB and glTF tests each measured 925
pixels changing under skin animation. Each format on each backend rendered eight consecutive
warm frames with zero new GPU buffers and textures.

The locked all-feature workspace suite passed 1,146 tests on Windows. The focused asset,
adapter, project, and scene run passed 315 tests. The locked editor and shared-viewport
all-target checks, the Wasm runtime core check, and the dependency and source boundary check
passed. [Integration notes](../architecture/baozi-and-fret-integration.md#baozi) describe the
adapter's mappings and runtime limits.

### Physically based environments, local shadows, and multisampling

HDR camera panoramas, cubemaps, and resident LDR sky images use a GPU bake keyed by immutable
source content. The bake produces diffuse irradiance, roughness-filtered GGX reflections, and a
device-shared BRDF lookup texture. A procedural sky remains available without image data. Point
and spot lights can opt into a pooled reverse-Z atlas. Directional cascades use geometric-normal
offsets scaled by the cascade's texel size and depth span. Opaque shadow casters need only the
camera and geometry bind groups.

An optional four-sample 3D camera resolves color into the shared raster. It preserves prior views
and supplies resolved reverse-Z depth to view overlays. Visible unskinned opaque and masked
instances with the same mesh, material, and winding share a GPU draw. Typed 3D material hooks
share the 2D material parameter encoding and validation. 2D lights use the actual influence
circle to select blockers and reuse uniform buffers and bind groups through camera motion.

The renderer suite passed 251 tests on Windows. DX12 and Vulkan each passed 33 native tests on
a GeForce RTX 4090, including lighting uniform reuse during camera motion and recovery after
an aborted IBL bake. Both backends read back distinct HDR diffuse, polished, and rough surfaces.
Both measured 3,741 point-shadow pixels, 1,038 spot-shadow pixels, and 264 CSM shadow pixels.
The subviewport probe found 82 antialiased edge pixels and changed one typed material while
preserving the other instance and the preceding view. Each probe rendered eight consecutive
frames without creating GPU textures or buffers. The editor, shared viewport, material-only
facade, and Wasm checks passed. Night Relay passed 37 tests.

### Fret HUD bridge

The [standalone bridge](../../examples/fret-bridge/README.md) records Fret into the final color
attachment on Nara's device, queue, and command encoder. It renders over a PBR camera or an
empty window target. A retained HUD keeps its prepared GPU state until its draw list or target
changes. The default graph uses the vendored Winit and omits `fret-host`, `nara_ui`, and
`nara_render_2d`. Enabling `stock-ui` exercises disabling `UiPlugin` in the plugin group.

On Windows with an RTX 4090, DX12 and Vulkan matched 13,608 HUD pixels across the PBR and
zero-camera readbacks. The window probes on both backends checked input consumption and
gameplay passthrough, cursor layers, ECS actions, audio submission, and the originating
gamepad's rumble request. With Fret revision `36ed0d851f`, the host IME query supplied the logical
candidate area. It widened as CJK preedit grew, and the commit changed the presented draw list.
Each mode observed eight steady frames with zero Nara buffer or texture creations, zero net
growth in Fret's buffer and texture counters, and zero Fret instance or atlas upload bytes.
Thirteen bridge tests passed. A file watcher retained the HUD during an invalid edit and applied
the subsequent valid edit.
Both backends also verified that a Fret world-space panel respects Nara's reverse-Z depth.
The cursor mapping test covers all 20 Fret cursor icons. Native candidate selection and physical
audio and rumble require separate device checks.
[Integration notes](../architecture/baozi-and-fret-integration.md#fret) record the host-side
decisions and verification results.

The active Nara and Open-GPUI lockfiles each resolve one crates.io `wgpu` 30.0.2. Both Windows
backends passed the immediate-data tile and sprite regression and the shared viewport's native
resize, paused refresh, and 120-frame resource reuse sample. The locked editor all-target
check passed. Open-GPUI's renderer-owned Vulkan lifecycle probe passed. The two independent
raw WGPU probes still panic in 30.0.2 if a surface is destroyed with an acquired texture live.
Nara borrows the surface for the lifetime of each acquired frame and presents or discards it
before surface release or reconfiguration.

### Texture mipmaps and compiled GPU passes

NIMG v2 stores tightly packed mip levels and supports BC4, BC5, and BC7. The Baozi importer
bakes separate texture products by sampling role and preserves explicit base-level-only
sampling. Color averages run in linear light and tangent-space normals are renormalized.
Devices without BC support expand the cooked blocks at upload time. NMAT3 and NTLS v2
retain mip selection and the bounded anisotropy clamp. Older products need to be re-cooked.

Each destination runs a compiled graph in the frame's single encoder and submission. The graph
orders 3D cascades, local shadows, depth, opaque and transparent draws, MSAA seed and depth
resolve, 2D sprites and tiles, lighting, individual Bloom steps, compositing, and overlays.
In-place attachment versions wait for previous readers. Unrelated attachments share a slot
only when their complete descriptors match and their lifetimes are disjoint. The graph owns
scratch attachment leases through submission, including the radiance intermediate on a cold
IBL bake. Screen overlays also run with no cameras.

On Windows 11 with a GeForce RTX 4090, both DX12 and Vulkan sampled all four test mip levels
of BC4, BC5, and sRGB BC7 with native compression and on a separate device with BC disabled.
The backends agreed on depth-masked skinned geometry and ordered transparency, including a
four-sample subviewport. Both passed the PBR, local-shadow, IBL, and mixed-camera MSAA
probes. The mixed-camera probe preserved preceding pixels and found 82 antialiased edge
pixels. Both Fret probes matched 13,608 HUD pixels across the PBR and zero-camera cases.
The window probes also verified Fret's IME handoff after presentation. A two-overlay readback
confirmed that queue uploads no longer overwrite another overlay's scratch texture before execution.
The native PBR and Fret probes retained their eight-frame zero-allocation checks.
The locked Windows workspace passed 1,184 regular tests. The dependency checks passed
and confirmed that the block encoder is absent from exported game builds.

### Relay Vault 3D reference game

[Relay Vault](../../reference-game-3d/README.md) is an independent desktop game. Its maintenance
robot uses a Baozi-cooked GLB with five materials, fourteen joints, and the Idle, Run, and Jump
clips. Three 128 × 128 textures cook to eight mip levels each in BC7, BC5, and BC4. The game
selects 8× albedo anisotropy and uses HDR IBL, directional cascades, local shadows, 4× MSAA,
multiscale Bloom, and ACES.

The fixed route checks a character sweep against a triangle-mesh floor and a convex ridge. A
CCD pulse produces both relay contact edges in one physics step and releases a hinged gate.
The fresh playback verifies 348 ticks and reaches the exit. Three locked nextest cases also
covered input across frames without fixed ticks, pause, and restarting a completed run. The
packaged audio probe played Vorbis and Opus on the mock mixer, held the position while paused,
and reversed the spatial cue's left and right peaks when the listener turned.

Windows Export produced `relay-vault.exe` (23,902,208 bytes) and a 21-product `game.npak`
(254,651 bytes). The archive matched Cook byte for byte. In the export directory with a
system-only `PATH`, both DX12 and Vulkan passed the independent GPU and native window probes.
The GPU probe measured over 27,000 changed pixels across three clips and 47 consecutive frames
with zero new GPU buffers or textures on each backend. The exported replay and mock audio
probes passed. Native speaker and gamepad input are separate platform checks.

### v0.1.0 API and feature profiles

The public facade provides `headless`, `2d`, `3d`, `full-2d`, and `full-3d`. The 2D
renderer is `nara::render2d`, alongside `nara::render3d` and the shared `nara::render_core`.
The dependency checks enforce a device-free `headless` graph, keep each dimension's renderer
and physics packages out of the other dimension's profile, and check the package versions
and the `wgpu 30.0.2` registry identity in all six active Nara lockfiles.

On Rust 1.95, Windows passed the five profile checks and the locked all-feature, all-target
workspace check. `runtime-core` and `headless` passed on `wasm32-unknown-unknown`. The root
facade has 904 Rust lines. Including tests and examples, the measured crate totals were
14,505 for `nara_render_core`, 19,781 for `nara_render_2d`, 6,762 for `nara_render_3d`, and
22,217 for `nara_ui`.

Ubuntu 26.04 under WSL2 passed the locked all-feature, all-target workspace check. Relay Vault
replayed all 348 ticks and passed the packaged mock audio probe. Software Vulkan drew all
three clips, produced 27,183 changed pixels, and rendered 47 steady offscreen frames without
allocating GPU buffers or textures. The Xvfb window probe passed against the exported archive
with Mesa's lavapipe ICD selected explicitly. The initial run with the default set of Vulkan
ICDs reported a desktop window retirement error.

#### Native device qualification

`GamepadPlugin` exposes a shared device inventory and route API. WinRT and evdev use Gilrs.
The macOS application main thread owns the GameController provider for extended gamepads.
It coalesces analog samples under queue pressure and reconciles with the delivered control
state of the same connection. The process-owned macOS provider can opt into CoreHaptics for
controllers exposing supported localities through `GCDeviceHaptics`. Linux device audio uses
CPAL 0.18.2. Enable `audio-device` for ALSA, or add `audio-pipewire` for native PipeWire with
ALSA fallback. Both full profiles enable `audio-pipewire`.

Windows passed 101 focused input and audio tests, including the default audio output probe
and two sequential Windows Gaming Input lifecycles. Night Relay passed 37 tests, and the Fret
bridge passed 13 tests with all features. The Fret window probe passed on DX12 and Vulkan
with both one PBR camera and zero cameras. Each run reported eight steady frames with zero
GPU buffer or texture creation and zero Fret instance or atlas uploads.

Ubuntu 26.04 under WSL2 passed the locked all-feature, all-target workspace check with PipeWire
in 8 minutes 48 seconds using the existing target directory. The locked Fret `native-devices`
configuration compiled there, and 99 focused input and audio tests passed. A PipeWire server
with a null sink exposed the Nara playback stream in its graph. The same stream test passed
against an ALSA null PCM with the PipeWire server absent. A Linux `uinput` controller exercised
the evdev connection, South press and release, and disconnect through the native input plugin.
With a one-event poll budget, the release reached the newly assigned seat on the same connection.
These checks used virtual devices.

From Windows, the `aarch64-apple-darwin` cross-check passed for the GameController and CoreAudio
crates and for the `windowed_clear` facade using Winit and WGPU's Metal bindings. The six
queue regression cases passed in a standalone Rust harness on Windows, and the macOS CI job
selects those cases in the crate. Cross-checks compile the bindings and the facade's native
configuration.

### v0.1.0 release candidate

The starter uses the registry WGPU release. Compound reload prepares every changed product
before publication and discards in-flight work from an earlier watcher epoch. Baozi keeps
working tangent frames when another primitive needs the derivative fallback.

The renderer checks the full submission's texture lease demand before recording. Cameras on
one target share the local shadow atlas and deduplicate environment bakes. The PBR probes cover
degenerate shadow projections, mirrored and mixed-sign skin palettes, and HDR energy conservation.

The Fret bridge filters shortcut text, resets cursor and IME on invalidation, and applies
window safe areas at logical scale. Its reverse-Z panel probe uses the presented 3D projection
for ray picking. The gamepad tests cover device lifecycle and CoreHaptics playback state.

Windows 11 on an RTX 4090 passed the PBR material, mixed render, MSAA, local shadow, HDR IBL,
and cooked-model probes on DX12 and Vulkan. The Fret GPU and window probes passed on both
backends, including the zero-camera menu and CJK composition. All four native window runs
recorded eight steady presentations with zero new GPU buffers or textures and zero Fret
instance or atlas upload bytes. Relay Vault verified its packaged spatial audio and 348 fixed
ticks, presented its native window on both backends, and sustained 46 consecutive steady GPU
frames on each. The macOS ARM64 cross-check compiled the GameController and CoreHaptics tests.

Cooking Relay Vault on Windows and Ubuntu 26.04 under WSL2 produced the same 21-product archive
with matching SHA-256 hashes. The Linux audio startup fallback passed with both `device` and
`pipewire` enabled in separate test runs. Relay Vault's ALSA-only build links `libasound.so.2`
without a PipeWire dependency. It passed replay, packaged audio, and native-window presentation
under Xvfb and lavapipe, with 46 consecutive allocation-free frames in the offscreen probe.
The Fret bridge passed 26 tests under WSL2. Its lavapipe probe passed the reverse-Z occlusion and
front-face ray-picking checks and recorded eight allocation-free frames per overlay mode.
Both native Fret window modes passed under Xvfb with X11 selected. On WSLg 1.0.73.2, a
separate Wayland-only repeat lost its connection when Weston exited with `SIGSEGV` in three
consecutive Fret runs. The lavapipe `vkcube` control passed between those attempts. A follow-up
ran the same Fret binary and Vulkan ICD against a separately launched Weston 14.0.2 compositor
with the headless Pixman backend. Both Wayland window modes passed the full input and allocation
probe. The same checkout still needs qualification on native Linux hardware.
The Ubuntu 26.04 WSL2 run of the hosted core test command passed all 1,037 selected tests,
with seven filtered out. With one Cargo build job, two test threads, and the checkout mounted
from Windows, the run took 16 minutes 23 seconds. The nested derive UI compilation was the
only test reported as slow.

The Windows checkout passed strict Clippy for the workspace, both reference games, and the Fret
bridge. Both full profiles passed the Rustdoc link gate, and the first 3D guide's Rust example
compiled. The two supported Wasm core configurations passed `cargo check`. The locked workspace
and Night Relay strict Clippy checks also passed on Ubuntu 26.04 under WSL2.

All 19 hosted jobs passed on Windows, Ubuntu, and macOS at `6a6f109`. The workflow took 48
minutes from creation to the last job's completion, including runner queues, and mixed cold
and restored Cargo caches. Ubuntu passed the X11 external UI presentation, editor overlay,
and Fret software Vulkan probes. The cold overlay job ran for 3 minutes 34 seconds after
34 minutes 37 seconds in the queue.

The hosted macOS workspace job at `6a6f109` passed all checks, including 16 GameController and
CoreHaptics state tests and one audio startup fallback test. The cold job took 8 minutes
53 seconds on `macos-latest`, after 16 minutes 17 seconds in the runner queue. With Cargo
caches restored, the same workflow's Ubuntu workspace Clippy job took 37 seconds and the
Windows Night Relay job took 1 minute 8 seconds. These timings cover individual jobs.
[Nara CI](https://github.com/Latias94/nara/actions/runs/46270536011)

The Open-GPUI Windows GPU host smoke uses a host queue receipt to check the original deferred
packet and compares each text receiver against its state before the scripted input. All seven
native WGPU host modes passed locally at `958244feb78`. The combined external, deferred, and
logical-root mode passed 20 additional runs. The hosted Windows GPU host job also passed,
including the original A and B producer GPU readbacks.
[Open-GPUI Windows GPU host job](https://github.com/Latias94/open-gpui/actions/runs/46272202050/job/141376863686)

The release follow-up exercises typed editor error sources and UUID dependency reads in Cook.
Windows passed 510 selected runtime and authoring tests and 100 RenderCore tests on each of DX12
and Vulkan. Eight simulated CoreHaptics playback tests passed, and the macOS ARM64 gamepad and
CoreHaptics test targets cross-compiled. Ubuntu 26.04 under WSL2 passed all 10 workspace doctests
with all features, including the acquired-surface borrow check. Strict Clippy passed for all
workspace features and targets. Workspace Rustdoc generated the `debug_draw` facade page with
strict intra-doc links. The generated starter passed its manifest and sidecar check, compiled in
source and cooked modes, and resolved one crates.io WGPU package at `30.0.2` across targets.

All 20 hosted jobs passed at `8afd90c` in 5 minutes 56 seconds from workflow creation. The new
workspace Rustdoc job verified all 10 doctests in 5 minutes 6 seconds. Workspace Clippy finished
in 1 minute 50 seconds with a restored cache. The hosted macOS workspace passed 19 native
gamepad and CoreHaptics state tests. [Nara CI](https://github.com/Latias94/nara/actions/runs/46285829528)

At `c138093`, all 20 jobs passed in both the normal and cache-free hosted runs. The longest
cache-free job was the Windows workspace at 10 minutes 12 seconds of execution. The macOS
workspace took 8 minutes 12 seconds and the Ubuntu workspace took 7 minutes 24 seconds. The
cache-free workflow took 80 minutes 53 seconds including GitHub runner queues.
[Normal CI](https://github.com/Latias94/nara/actions/runs/46327012157) · [Cache-free CI](https://github.com/Latias94/nara/actions/runs/46327026208)

Both 20-job matrices also passed at `e417b50`, with the Darwin process cleanup fix and Relay
Vault's fixed replay checkpoints. The longest cache-free job executed in 9 minutes 24 seconds.
The cache-free matrix took 41 minutes 48 seconds from dispatch to completion, including queues.
The normal matrix took 30 minutes 57 seconds, with a longest job of 2 minutes 45 seconds.
[Normal CI](https://github.com/Latias94/nara/actions/runs/46336426054) · [Cache-free CI](https://github.com/Latias94/nara/actions/runs/46336426576)

On Apple M4 with macOS 27.0 and Rust 1.95.0, native Metal passed the PBR material contrast, mixed
2D and 3D, mirrored skins, MSAA, local shadows, HDR IBL, cooked-model, and first-presentation
probes. Relay Vault replayed 348 fixed ticks, presented its game window, and rendered all three
pilot clips with 27,274 changed pixels and 46 consecutive frames without new textures or buffers.
Its 21-product archive at `e981a30` matched a Windows recook at the same engine source cut, with
SHA-256 `ac3bb734a7c5f99e96c4daf65c9ce4b53ac23557414eeefe6183e7de6c70209d`.

The Metal Fret bridge passed 26 tests, reverse-Z panel picking and occlusion, and the PBR and
zero-camera windows. Both native window modes passed the scheduled CJK IME check and eight
consecutive frames without GPU allocation or Fret instance or atlas uploads. CoreAudio played the
Opus device probe and kept the stream position fixed on pause before resuming. Nineteen macOS
gamepad and CoreHaptics state tests passed on the M4. GameController reported no connected
physical controllers during the device inventory check.

On macOS 27.2.1 with an M4 Pro and a 120 Hz display at 2× scale, three 240-frame static captures
completed at 119–120 GPUI submissions per second with zero GPUI draws. With viewport rendering
on a worker and matching image submission receipts, the follow-up sampled the viewport callbacks,
deferred preparation, and native renderer call. Three 240-frame static runs at 118.5–120.0
submissions per second recorded 0.706–0.710 ms p50 and 1.094–1.710 ms p95 with zero GPUI draws.
Deferred preparation alone took 0.170–0.175 ms p50. The earlier Windows DX12 run at 30 Hz recorded
0.735 ms p50 and 0.841 ms p95 with 240 retained submissions and no GPUI draws. The 0.5 ms target
remains open.

Sharing one retained scene snapshot with AppKit reduced deferred preparation to 0.047–0.052 ms
p50. Three runs still delivered 240 retained-only frames at 119–120 submissions per second. The
sampled foreground p50 ranged from 0.711 to 1.465 ms and the p95 from 1.220 to 2.431 ms. The
native renderer call accounted for most of the remaining variation.

After the presentation ordering fixes, three follow-up runs each delivered 240 viewport frames
and 240 retained native submissions at 119.98–120.00 Hz. Sampled foreground time was
0.525–0.589 ms p50 and 0.748–0.829 ms p95, including platform renderer calls, deferred preparation,
and the viewport's request, publication, and receipt handling. Framework completion ingress and
unrelated dispatch were outside the sampled intervals.

Deduplicating the retained geometry scopes brought deferred preparation down to
0.008–0.009 ms p50. Three 240-frame captures on that Open-GPUI revision reached 119.93–119.99 Hz
with zero GPUI draws. Sampled foreground time ranged from 0.504 to 0.802 ms p50 and from 0.743 to
1.550 ms p95. [Open-GPUI presentation commit](https://github.com/Latias94/open-gpui/commit/13deaa38e41)
Five subsequent 240-frame static captures on the same machine reported 0.533–1.146 ms p50
and 0.769–1.569 ms p95 at 119.48–119.99 Hz. The probe rejected one additional run after a
GPUI draw occurred during the static sample.

The macOS editor reproduced `EPERM` when Darwin refused a signal to an exited process group.
The process owner now checks for active members before accepting that result and retains the
waitable leader until reap. All six native supervision tests passed, including natural exit with
descendants, restart, output limits, and a short-lived producer. On M4 Pro the editor passed
Schema refresh, edit, Undo, Redo, save, reopen, sprite placement, and physical resize. It drew
60 retained frames with zero new textures or buffers and refreshed once from idle. The Inspector
presented in a peer window and its placement survived a layout round trip. Night Relay launched
with the edited four-shield snapshot, acknowledged Pause, Step, and Resume, and was reaped by Stop.
Open-GPUI passed 35 macOS tests for the display roster and physical placement used by the peer window.
The editor workspace passed 52 Windows tests, including the native GPU target reuse test. The
macOS editor probe selected a new entity during an in-flight render and verified its selection
after the Scene View presented in another native window.
The macOS hot-reload probe verified an asset rename and presented three edits each for texture,
scene, prefab, material, and shader. Median edit-to-presentation times ranged from 76.1 to 84.4 ms.
After the smoke probe learned to wait for the dock's layout capture lease, three consecutive
native runs passed with the layout round trip and Scene View transfer enabled.

On Windows DX12 the final release editor passed the same layout and presentation checks, retained
60 frames without new GPU textures or buffers, and completed supervised Play with the edited
four-shield snapshot. The first run hit the probe's four-minute build timeout. The full probe
passed after a separate build populated the Play cache. Strict editor Clippy and all 52 editor
tests passed on Windows.

Run the full hosted matrix without Cargo cache restore or save with
`gh workflow run ci.yml --ref refactor/v2-clean-architecture -f cold=true`.
Release sign-off requires native Linux hardware results, macOS physical GameController input and
CoreHaptics output, and a timed cold hosted run of the release candidate. Tag `v0.1.0` after those
gates pass.

## Open-GPUI packages

| Package | Responsibility |
| --- | --- |
| `gpui` | Entities, elements, layout, events, focus, retained frames, window model, and headless test support |
| `gpui_wgpu` | Unified renderer, atlas, and external image imports |
| `gpui_platform` | Windows, macOS, and Linux native services |
| `gpui_macros` | Core derives and action macros |
| `gpui_base` | Unstyled interaction primitives |
| `gpui_docking` | Thin adapter to the pure Rust `dockspace` model |
