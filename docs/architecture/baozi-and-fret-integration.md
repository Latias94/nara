# Baozi and Fret integration notes

## Baozi

### Companion files, caching, and reload

Baozi requests model companions through `AssetIo`. A glTF file can reference a binary buffer
and images, and an OBJ file can reference an MTL file that has its own relative texture paths.
Nara resolves those reads under the registered asset root. The import cache fingerprints the
bytes actually read, so each companion edit invalidates the affected model. A bundle with an
unavailable optional companion bypasses persistent caching until its inputs can be verified.
[Baozi I/O adapter](../../crates/nara_import_baozi/src/io.rs)

A save can leave a companion image temporarily invalid. Nara keeps the last usable products
published after a failed import. When the image becomes readable again, the watcher updates
the existing handles. The delivery tests changed a glTF buffer, an MTL file, and both external
images. The native watcher recovered an invalid OBJ texture on its original handle.
[Delivery tests](../../crates/nara_project/tests/baozi_delivery.rs)

### Mapping to runtime products

Skin weights address slots in an ordered joint palette. The imported model now stores the exact
model node for each palette slot and stable node UUIDs for animation targets. That required
Nara's NMDL v2. Older NMDL products need to be cooked again. Standalone exports of GLB, glTF,
OBJ, STL, and PLY passed DX12 and Vulkan readback, including visible skin animation in the
GLB and glTF cases. Baozi runs during authoring and Cook. The exported game reads cooked
products with its own loaders. [Skin adapter](../../crates/nara_import_baozi/src/geometry/skin.rs)
· [Verification](../plans/v2-refactor-master-plan.md#baozi-model-import-and-standalone-delivery)

Nara's importer rejects data its products cannot represent, including morph targets, model
camera and light attachments, and material extensions such as clearcoat and transmission.
Rendering these inputs requires Nara runtime and cooked-format support. The existing adapter
preserves Baozi's typed failure and adds its format detail fields to the diagnostic shown by
Nara. [Geometry conversion](../../crates/nara_import_baozi/src/geometry.rs)
· [Material conversion](../../crates/nara_import_baozi/src/appearance.rs)

Relay Vault's first Cook failed at `gltf.invalid_accessor`. This Baozi revision requires an
explicit stride for short-component vertex attributes. The asset generator declares a
four-byte stride for each packed `JOINTS_0` view before writing the GLB.
[Asset generator](../../reference-game-3d/tools/generate_assets.py)

### Texture roles and mipmaps

A glTF image can back several material slots. The adapter shares color products only when
their transfer function matches and emits separate normal and occlusion products even when
they point to the same source image. Color filtering averages in linear light, and normal
filtering renormalizes vectors. On block-aligned images the bake uses BC7 for color or general
data, BC4 for red-channel occlusion, and BC5 for normals whose positive Z can be reconstructed
from XY. Other normals keep all three channels. Unaligned images retain RGBA8 mip chains.
An explicit glTF minification mode without mipmapping still samples only the base level.
[Image baking](../../crates/nara_import_baozi/src/appearance/images.rs)
· [Sampler mapping](../../crates/nara_import_baozi/src/appearance.rs)

### Baozi interface that would help

The adapter derives material and image product keys from the glTF object index. It currently
extracts that index from Baozi's versioned namespaced locator string and ignores source byte
ranges, which can shift on ordinary edits. A typed object index would remove this string parsing
from the adapter. [glTF locators in the adapter](../../crates/nara_import_baozi/src/appearance.rs)

## Fret

### Shared WGPU and steady rendering

The bridge records into Nara's final render pass using the same device, queue, and encoder.
Cargo identifies a package by its source as well as its name and version. The old WGPU Git
pin also lacked the `TextureFormat::is_srgb()` method Fret calls. Nara, the bridge, and the
companion Open-GPUI integration resolve the crates.io `wgpu 30.0.2` release. The bridge
uses Nara's vendored Winit and four hostless Fret crates at revision `36ed0d851f`.
[Dependency contract](adr/ADR-001-workspace-and-dependency-law.md)
· [Bridge manifest](../../examples/fret-bridge/Cargo.toml)

The previous Fret revision uploaded instance data when preparing an unchanged nonempty draw
list, so the host cached preparation. Fret now tracks the draw-list identity and revision, render
target, queue, and renderer resources. The bridge retains its draw list when layout or paint
invalidation produces the same commands and glyphs, as when the pointer hovers over static text.
It retains one pass state per target and calls Fret's preparation each frame. DX12 and Vulkan each
passed eight steady frames per window mode on Windows. Fret reported zero instance and atlas
uploads and zero net growth in its native buffer and texture counters. Nara created zero buffers
or textures during the sample.
[Overlay](../../examples/fret-bridge/src/overlay.rs)

`PassTargetKey::with_depth_compare` now lets Fret share Nara's reverse-Z scene depth. The
offscreen probe renders a `WorldSpace3D` panel in the 3D view overlay and compares `GreaterEqual`
with an `Always` control and a panel-free capture. Both Windows backends passed the visible and
mesh-occluded pixel checks. The interactive HUD records into final color as a screen overlay.
[GPU probe](../../examples/fret-bridge/src/gpu_probe.rs)

### Input and IME

Fret's input response identifies consumed events and reports a cursor. The bridge maps all 20
Fret cursors, including resize, move, and status cursors, to Nara's cursor layers. It preserves
unconsumed gameplay input and targets rumble at the controller that activated the UI. The window
probe covers ECS actions, audio submission, and the rumble request with a synthetic seat on the
actual window.
[Input bridge](../../examples/fret-bridge/src/input.rs)
· [Window probe](../../examples/fret-bridge/src/probe.rs)

The interactive `native-devices` mode needs the process-owned Gilrs provider for physical
rumble on Windows and for evdev on Linux. The reusable Windows provider supplies input with
force feedback disabled. On macOS the bridge uses the main-thread GameController provider,
which reports rumble as unavailable. [Bridge entry point](../../examples/fret-bridge/src/main.rs)

Fret receives CJK preedit and commit events. After layout and extraction, the bridge reads
`UiTree::ime_query()` and publishes its surface-local logical area when the corresponding
swapchain frame presents. Fret reports the marked text area during composition and the caret
area otherwise. The bridge clears the window intent on surface invalidation. It enables
dictionary segmentation through `fret-core/complex-scripts`. Both Windows backends verified that
the area grows with the preedit and that committing CJK text changes the presented draw list.
A test at 2× scale checks the logical bounds of the marked text and the post-commit caret.
[HUD](../../examples/fret-bridge/src/hud.rs)

Fret also exposes a password IME purpose. Nara's `WindowImeState` carries enablement and a
candidate area, which are sufficient for the example's plain-text callsign field. Native
candidate selection and physical audio and haptics require separate device checks.
[Window IME state](../../crates/nara_window/src/lib.rs)
