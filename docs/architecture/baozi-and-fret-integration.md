# Baozi and Fret integration notes

## Baozi

### Companion files, caching, and reload

Baozi requests model companions through `AssetIo`. A glTF file can reference a binary buffer
and images, and an OBJ file can reference an MTL file that has its own relative texture paths.
Nara resolves those reads under the registered asset root and gives Baozi bounded, shared byte
snapshots. The `NIC1` cache records each complete snapshot's fingerprint in the bundle's
dependency manifest. This covers data outside the ranges the parser uses and lets subsequent
reads reuse the same bytes. A bundle with an unavailable optional companion bypasses
persistent caching until its inputs can be verified.
[Baozi I/O adapter](../../crates/nara_import_baozi/src/io.rs)

A save can leave a companion image temporarily invalid. A reload prepares every resident
product from the new bundle before publishing any of them. Failed preparation preserves the
last usable values, and a watcher notification invalidates older in-flight imports before
they can publish. When the image becomes readable again, the watcher updates the existing
handles. The delivery tests change a glTF buffer, an MTL file, and both external images.
The native watcher recovers an invalid OBJ texture on its original handle.
[Delivery tests](../../crates/nara_cook/tests/integration/baozi_delivery.rs)

### Mapping to runtime products

Skin weights address slots in an ordered joint palette. The imported model stores the exact
model node for each palette slot and stable node UUIDs for animation targets. Standalone exports of GLB, glTF,
OBJ, STL, and PLY passed DX12 and Vulkan readback, including visible skin animation in the
GLB and glTF cases. `nara_cook` uses Baozi during 3D authoring and Cook when `baozi-importer`
is enabled. The default `nara_cli` build enables it. The exported game reads cooked products
with its own loaders. [Skin adapter](../../crates/nara_import_baozi/src/geometry/skin.rs)
[Verification](../plans/v2-refactor-master-plan.md#baozi-model-import-and-standalone-delivery)

The adapter normalizes animation keyframe quaternions in `f64` before storing them as `f32`.
This preserves finite, nonzero rotations whose squared length would overflow or underflow in
`f32`.
[Animation adapter](../../crates/nara_import_baozi/src/animation.rs)

NMDL v1 stores cameras, punctual lights, node morph weight overrides, optional `NCHR` v1 character
rig links (`HAS_CHARACTER_RIG`), and typed skeletal/pose-database clip links (`HAS_TYPED_CLIPS`).
NMSH v1 preserves dense and sparse morph target deltas and mesh default weights. Morph animation is
stored in indexed scalar NPAN v1 tracks, while skinned and character models also emit compressed
`PCLIP` skeletal clips (`NpakEntryKind::SkeletalClip`) via `prepose-baozi` and `prepose-cook`
(and streaming `PDB0` pose databases via `cook_pose_database`). NMAT v1 preserves PBR, unlit,
clearcoat, sheen, native VRM 1.0 MToon (`ShadingModel3d::MToon` + `MToonDescriptor`), and per-slot
texture transforms. The 3D renderer uses those material parameters and texture mappings directly.
Unsupported extensions such as `KHR_materials_transmission` and `KHR_materials_ior` return import
errors.
[Geometry conversion](../../crates/nara_import_baozi/src/geometry.rs)
[Material conversion](../../crates/nara_import_baozi/src/appearance.rs)

Baozi revision `7baa112` rejects a tightly packed `UNSIGNED_BYTE VEC4` `JOINTS_0` accessor
whose buffer view omits `byteStride`. A local reproduction adapted from Cesium's `RiggedSimple`
failed with `gltf.invalid_accessor`. Adding only `byteStride: 4` made Cook succeed. Khronos glTF
Validator `2.0.0-dev.3.10` reported zero errors for both files. The current pin accepts the tight
packing. Relay Vault's asset generator omits the redundant stride. The delivery tests use both
the unmodified upstream U16 `RiggedSimple` and a separate packed U8 fixture.
[Source model](https://github.com/KhronosGroup/glTF-Sample-Assets/tree/e124e8d/Models/RiggedSimple)
[Baozi revision](https://github.com/Latias94/baozi/commit/59d83757e3b0f0da3cf440357edac55fcc3e2704)
[Asset generator](../../reference-game-3d/tools/generate_assets.py)

### Texture roles and mipmaps

A glTF image can back several material slots. The adapter shares color products only when
their transfer function matches and emits separate normal and occlusion products even when
they point to the same source image. Color filtering averages in linear light, and normal
filtering renormalizes vectors. On block-aligned images the bake uses BC7 for color or general
data, BC4 for red-channel occlusion, and BC5 for normals whose positive Z can be reconstructed
from XY. Other normals keep all three channels. Unaligned images retain RGBA8 mip chains.
An explicit glTF minification mode without mipmapping still samples only the base level.
If Baozi cannot generate tangents for one primitive's geometry or UVs, that primitive uses
the renderer's screen-space derivative fallback. Other primitives retain their tangents.
[Image baking](../../crates/nara_import_baozi/src/appearance/images.rs)
[Sampler mapping](../../crates/nara_import_baozi/src/appearance.rs)

Khronos `MetalRoughSpheresNoTextures` and `WaterBottle` cooked together into a 231-product
NPAK and passed pixel readback and native presentation on Windows with DX12 and Vulkan. The
water bottle's four 2048 × 2048 source images produced five texture products because occlusion
and metallic-roughness share one source. The cold debug Cook spent about ten minutes processing
the archive. A repeat took 3.3 seconds with both import bundles cached. The example uses a
release Cook for the large textures.
[PBR sample instructions](../../README.md#examples-3d-pbr--verification)

The Khronos `CompareClearcoat` fixture also uses `KHR_materials_ior`, which the Nara adapter
rejects. Baozi `0.4.0` defaults to `GltfOptions::khronos_validator()` matching Khronos
`glTF-Validator 2.0.0-dev.3.10`: the `0.999952434`-length float normals in `ClearCoatTest` fall
within the Khronos direction tolerance (`0.00674`), while raw JSON node rotations outside `[-1, 1]`
and quantized U8 skin weights whose encoded components exceed `255` are rejected in strict mode.
For `.vrm` sources, the adapter retries `ImportMode::Strict` `InvalidData` failures in
`ImportMode::Lenient` while retaining all `ImportReport::diagnostics` and recording
`ModelImportWarning::VrmLenientFallback`. `geometry::prepare` chains `NormalizeVrm` before
`ConvertSpace::wgpu()`, then `SanitizeAnimations::for_character().with_min_key_interval_sec(1e-9)`,
`BakeEulerRotations`, and `ReorderSkinPalette`. `VRMC_materials_mtoon` is cooked natively to
`NMAT` v1 (`ShadingModel3d::MToon` with all six MToon texture roles, outline parameters, UV
animation, and `transparentWithZWrite`/`renderQueueOffsetNumber`) with no PBR fallback degradation,
while also exposing typed descriptors via `ModelImportReport::mtoon_materials`. Unified
`parent < child` VRM 1.0 character rigs (humanoid bones, SpringBone chains with extended
`sphere/capsule.inside` and `plane` colliders, node constraints, LookAt, and expressions) are
extracted with `afterpose-baozi`, cooked to `NCHR` v1 (`NpakEntryKind::CharacterRig`), and exposed
via `ModelImportReport::{vrm, character_rig}`. `nara_cook` validates `NCHR` unconditionally and
validates `PCLIP` (`NpakEntryKind::SkeletalClip`) and `PDB0` (`NpakEntryKind::PoseDatabase`) under
the `3d` Cook feature, while keeping `prepose-cook`, `prepose-baozi`, and `afterpose-baozi`
strictly in authoring/import crates outside shipping runtimes.
[CompareClearcoat](https://github.com/KhronosGroup/glTF-Sample-Assets/tree/e124e8d/Models/CompareClearcoat)
[ClearCoatTest](https://github.com/KhronosGroup/glTF-Sample-Assets/tree/e124e8d/Models/ClearCoatTest)

The binary `TextureTransformMultiTest` also fails Baozi's unit direction check, at accessor 18.
The separate `TextureTransformTest` glTF and its companion files cook successfully. The PBR
viewer frames imported geometry from the front of Baozi's WGPU scene space, along `-Z`.
[TextureTransformMultiTest](https://github.com/KhronosGroup/glTF-Sample-Assets/tree/e124e8d/Models/TextureTransformMultiTest)
[TextureTransformTest](https://github.com/KhronosGroup/glTF-Sample-Assets/tree/e124e8d/Models/TextureTransformTest)

Unmodified `ClearCoatCarPaint`, `CompareSheen`, `UnlitTest`, `TextureTransformTest`, and
`AnimatedMorphCube` cooked into one 45-product archive. All five passed `pbr_demo --verify-model`
on Windows DX12 and Vulkan, with eight allocation-free GPU frames each. `AnimatedMorphCube`
changed 8,182 output pixels during playback. `ClearCoatCarPaint` presented a native frame on
both backends.
[Khronos models](https://github.com/KhronosGroup/glTF-Sample-Assets/tree/e124e8d/Models)

### Source identity and binary STL compatibility

Baozi exposes the source ordinals of glTF nodes, meshes, skins, materials, images, cameras, lights,
and animations through typed accessors. Within the imported scene, Nara uses unique nonempty
names for materials, meshes, and skins. An image uses its unique name, then its unique external
URI, then its source ordinal. A model node uses its root-to-node name path derived inductively
per segment when it and every ancestor along that path are uniquely named among their siblings;
any unnamed, generated, or ambiguous ancestor disqualifies its entire subtree to source-ordinal
IDs. Extra mesh placements use their parent UUID and a local ordinal. The adapter uses distinct
ordinal keys for unnamed or ambiguous items. Named references do not fall through to those keys
after a rename or a newly ambiguous name. Animation names still use Baozi's document-wide count.

Authoring tools can call `nara_import_baozi::import_with_report` to inspect duplicate-name
fallbacks, including the affected product keys and node IDs, and locate geometry repairs by
mesh and primitive ordinal. The report also carries Baozi's warning codes and source locations.
When a re-export removes a referenced product, Cook identifies the source and the scene or
asset that references it.

The cache key includes the adapter version `nara.baozi.v1+baozi-0.4.0` and the cooked product format version.
The primary model ID comes from its source sidecar. The adapter retains typed Baozi errors with
their reported path and error code.
[Baozi source-ordinal change](https://github.com/Latias94/baozi/commit/447bb53f)

OBJ mesh and node keys are scoped to objects, not groups. OBJ diffuse images are decoded by
their byte signatures because MTL supplies a filename in the texture declaration.
[Geometry conversion](../../crates/nara_import_baozi/src/geometry.rs)

The API upgrade revealed a missing binary STL color path. Baozi now preserves `COLOR=` RGBA,
explicit facet colors, and the alpha mode used by Nara's existing STL products.
[Baozi STL fix](https://github.com/Latias94/baozi/commit/b0984031)

Nara uses Baozi's strict import mode with format-specific options. glTF with no authored normals
uses generated flat normals and retains the previous 1,024-level depth limit. OBJ uses diffuse
maps, takes the last MTL definition, and reads individual `mtllib` entries, so a multi-library
import can reuse its cache. Undefined OBJ materials warn and use the default white Phong
material. PLY validates and skips extra declared elements and list properties.
[Adapter options](../../crates/nara_import_baozi/src/io.rs)

## Fret

`presentation-ui` installs the hostless overlay in a game. `UiDocument::from_fretb` mounts an
exported component from a verified Fret v1 image and retains its state. Code that embeds an image
can supply authored host keys via `FretHostBindings`. `mount_ui_asset` loads a cooked Fret package
(`NUID`) with its binding metadata and typed resources from an NPAK. `full-2d`, `full-3d`,
`nara_ui/runtime`, and shipping reference games link zero `fret-compiler` or `fret-syntax`.
For source preview, enable `ui-source` directly or through `dev-2d` and `dev-3d`.
For development import and hot reload, enable `ui-authoring` and
`asset-watch`, register the Fret importers on the project source, and install
`ProjectImportWatchPlugin` after `AssetPlugin`. A sprite with `texture: asset("ui.atlas.json/panel")`
resolves to a region and its nine-slice insets in the cooked UI atlas (`NUIA`). Use a portable
relative sprite name after the atlas path. `@material("pulse.ui.wgsl")` and its `.ui.wesl`
counterpart use the Fret custom quad interface. Cook requires an existing Fret shader for every
`@material` and accepts empty parameter lists. Project documents can import the bundled App Kit
from `@fret_ui/app` and its icons from `@fret_ui/icons`.

Cook checks both material languages against Fret's portable material policy and the standard
frame bindings. Live frames and reload previews use the actual attachment extent and the
current `RenderMemoryBudget`, then the installed `ResolvedRenderConfig.memory`, then the platform
default. Nara's CompactTbdr, BalancedUma and Desktop map to Fret's Compact, Balanced and Desktop.
Staged renderers apply the current GPU and text limits at publication. Custom materials cover
both the default isolation target and Compact's RGBA8 sRGB layers.

Graph allocations and declared history pairs reserve space before UI recording. Each pass
converts the remaining submission budget to whole megapixels at eight bytes per sample for
RGBA16F safety. Its peak offscreen attachment bytes reduce the next view or surface's allowance.
The renderer divides the pressure-adjusted atlas cap across mounts. Public and private atlases
share each mount's byte and page limits. The first page goes to public text. Public glyph
prewarm uses the same world-space Auto distance field as the live draw.

Source and cooked documents both use `MountedBundle`. A password editor binds a `String`.
Nara rechecks physical write paths after conditional mounts, layout feedback, event publication
and reload. A newly private path invalidates cached host contracts and stays private through
hiding and recreation. Public projection and snapshots exclude those paths.
Development reloads settle controller outputs on a detached candidate with the live locale,
HUD scale, registered font faces, and private editor values. After resource admission, successful
reloads retain compatible nodes and their input state.

Check embedded examples, HUDs, and runtime fixtures with
`cargo run --locked -p nara_ui --features fret-authoring --example rebuild_fretb -- --check`.
Pass `--write` to rebuild them after editing the matching `.fret` sources.

[First game](../../examples/first_game.rs)
[Fret authoring](../../crates/nara_ui/src/authoring.rs)

### Shared WGPU and steady rendering

`nara_ui` records into Nara's final render pass using the same device, queue, and encoder.
Cargo identifies a package by its source as well as its name and version. The old WGPU Git
pin also lacked the `TextureFormat::is_srgb()` method Fret calls. Nara, `nara_editor`, and Fret
resolve the crates.io `wgpu 31.0.1` release. The active Fret v1 revision
`f9eb5aa54e171c4e3e78bf4888b13d2296f381a0` pins the compiler, hostless runtime, atlas parser,
and shared quad ABI used by Cook.
[Dependency contract](adr/ADR-001-workspace-and-dependency-law.md)
[Fret revision](https://github.com/fret-ui/fret/commit/f9eb5aa54e171c4e3e78bf4888b13d2296f381a0)

Earlier Fret integrations uploaded instance data when preparing an unchanged nonempty draw
list, so the host cached preparation. The current renderer tracks the draw-list identity and revision, render
target, queue, and renderer resources. The game UI retains its draw list when layout or paint
invalidation produces the same commands and glyphs, as when the pointer hovers over static text.
It retains one pass state per target and calls Fret's preparation each frame. DX12 and Vulkan each
passed eight steady frames per window mode on Windows. Fret reported zero instance and atlas
uploads and zero net growth in its native buffer and texture counters. Nara created zero buffers
or textures during the sample.
[Overlay](../../crates/nara_ui/src/overlay.rs)

`PassTargetKey::with_depth_compare` now lets Fret share Nara's reverse-Z scene depth. The
offscreen probe renders a `WorldSpace3D` panel in the 3D view overlay and compares `GreaterEqual`
with an `Always` control and a panel-free capture. It projects the panel's logical point through
the active PBR `Camera`, casts the pointer ray back to the same panel transform, and dispatches one
`Ray3D` action. Back-face and out-of-bounds rays are rejected. The desktop HUD records into final
color and applies the presented window's safe-area insets as logical root padding.
[GPU probe](../../tests/integration/ordered_hierarchy.rs)

### Input and IME

Fret's input response identifies consumed events and reports a cursor. Nara maps all 20
Fret cursors, including resize, move, and status cursors, to Nara's cursor layers. It preserves
unconsumed gameplay input and targets rumble at the controller that activated the UI. The window
probe covers ECS actions, audio submission, and the rumble request with a synthetic seat on the
actual window.
[Input routing](../../crates/nara_ui/src/input_route.rs)
[Window probe](../../examples/game_ui/verify.rs)

Run the game UI example with `gamepad` and `audio-device` to use the process-owned provider for
rumble on Windows and for evdev on Linux. The reusable Windows provider supplies input with
force feedback disabled. On macOS the example uses the main-thread GameController provider and
opts into CoreHaptics when the controller exposes supported haptic localities.
[Game UI example](../../examples/game_ui/main.rs)

Fret receives CJK preedit and commit events. After layout and extraction, Nara queries
`UiTree::ime_query_for_seat` for the primary seat. When the matching frame presents, the
window publishes the single-line caret anchor and retains the IME owner even when clipping
hides that anchor. Nara clears the window intent on surface invalidation and enables dictionary
segmentation through `fret-core/complex-scripts`. The unified UI passed the CJK preedit and
commit probes on DX12 and Vulkan. Earlier Apple M4 Metal evidence comes from the retired bridge.
The 2× document test checks logical anchor coordinates during CJK preedit, after commit and
after a safe-area offset. It also verifies a zero-size clipped anchor, retained editor ownership
and recovery at the same coordinates when the clip opens.
Keyboard shortcuts and control characters stay out of the text field. Windows AltGr remains
available for text entry. Surface invalidation withdraws both the IME intent and the Fret cursor hint.
[Document tests](../../crates/nara_ui/tests/integration/document.rs)

Fret also exposes a password IME purpose. Nara's `WindowImeState` carries enablement and a
candidate area, which are sufficient for the example's plain-text callsign field. Native
candidate selection and physical audio and haptics require separate device checks.
[Window IME state](../../crates/nara_window/src/lib.rs)
