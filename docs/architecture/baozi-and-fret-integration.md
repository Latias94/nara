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
companion Open-GPUI integration now resolve the crates.io `wgpu 30.0.2` release. The bridge
uses Nara's vendored Winit and Fret's hostless crates.
[Dependency contract](adr/ADR-001-workspace-and-dependency-law.md)
· [Bridge manifest](../../examples/fret-bridge/Cargo.toml)

Fret can upload instance data when it prepares an unchanged, nonempty draw list. The host
retains Fret's prepared pass state until the draw revision, surface, or attachment format
changes. DX12 and Vulkan each presented eight steady frames with zero instance and atlas
upload bytes, zero Nara buffer and texture creations, and zero net growth in Fret's native
buffer and texture counters. The bridge kept the same registration contract when Nara
split the renderer into graph nodes. Both backends revalidated the PBR and zero-camera
paths. [Overlay](../../examples/fret-bridge/src/overlay.rs)

### Input and IME

Fret's current input response identifies consumed events, action and cue output, and six cursor
icons. Nara maps those icons to its cursor layers, preserves unconsumed gameplay input, and
targets rumble at the controller that activated the UI. The window probe covers ECS actions,
audio submission, and the rumble request. It uses a synthetic seat on the actual window.
[Input bridge](../../examples/fret-bridge/src/input.rs)
· [Window probe](../../examples/fret-bridge/src/probe.rs)

The interactive `native-devices` mode needs the process-owned Gilrs provider for physical
rumble on Windows and for evdev on Linux. The reusable Windows provider supplies input with
force feedback disabled. On macOS the bridge uses the main-thread GameController provider,
which reports rumble as unavailable. [Bridge entry point](../../examples/fret-bridge/src/main.rs)

Fret receives CJK preedit and commit events. The bridge derives the candidate area from Fret's
active UTF-16 caret and laid-out text bounds. It publishes the area in logical pixels when the
corresponding swapchain frame presents and clears it on surface invalidation. Fret's Parley
dependency also needed its `complex-scripts` feature for CJK segmentation. Both Windows
backends passed candidate movement and commit checks. Native candidate selection and physical
audio and haptics require separate device checks. [HUD](../../examples/fret-bridge/src/hud.rs)

### Fret interfaces that would help

- **Depth comparison in `PassTargetKey`.** The current Fret world-space pipeline uses
  `LessEqual`. Exposing the depth comparison would let Fret record a panel into Nara's
  reverse-Z view pass with `GreaterEqual` and participate in world occlusion. Both
  the pipeline descriptor and its cache key need the comparison.
- **Host IME query.** A public composition intent and logical candidate rectangle would let
  hosts use the same caret and layout calculation without reconstructing it in each bridge.
- **Cursor and text configuration.** More resize and status cursor icons would improve host
  mapping. A Fret feature forwarding Parley's `complex-scripts` setting would let hosts
  opt into dictionary segmentation through Fret's dependency surface.
