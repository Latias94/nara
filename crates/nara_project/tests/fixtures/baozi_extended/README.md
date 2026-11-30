# Baozi M11B delivery fixtures

Copy the five model files under the test project's asset root and keep `pixel.png` next to
`materials.gltf`. Explicit test sidecars use `nara.baozi` for the models and `nara.image` for
the PNG. The four authored glTF files embed their geometry buffers. The external PNG can be
edited independently to exercise companion reload. Values below are in glTF source space.

## RiggedSimple/RiggedSimple.glb

**Rigged Simple** by Cesium (2017), licensed under CC BY 4.0. `RiggedSimple.glb` and
`RiggedSimple/LICENSE.md` are unmodified copies from Khronos glTF-Sample-Assets revision
`e124e8d8d7330a5372bc2b4d00d39a4a9d7997ea`. The GLB contains 160 vertices, 564 indices,
`UNSIGNED_SHORT VEC4` joint rows with an 8-byte stride, and the skin palette `Bone`, `Bone.001`.
The unnamed animation targets `Bone.001` with translation, rotation, and scale channels. Each
channel has 50 linear keys spanning about `0.04166662` to `2.083333` seconds.
[Upstream model](https://github.com/KhronosGroup/glTF-Sample-Assets/tree/e124e8d8d7330a5372bc2b4d00d39a4a9d7997ea/Models/RiggedSimple)
· [Source license](RiggedSimple/LICENSE.md)

## morph.gltf

The triangle uses source vertices `[0, 0, 0]`, `[1, 0, 0]`, and `[0, 1, 0]`. Target 0 has sparse
position, normal, and tangent accessors with implicit zero base values. Only vertex 1 changes.
Its deltas are `[0, 0, 0.5]`, `[0, 0.5, -0.125]`, and `[0, 0.25, 0]`, respectively. Target 1 has
dense position deltas `[0, -0.25, 0]`, `[0.25, 0, 0]`, and `[0, 0.25, 0]`.

`MorphTriangle` defaults to `[0.25, 0.5]`. `MorphDefault` inherits those weights and
`MorphOverride` sets `[0.75, 0.125]`. The `MorphWeights` animation targets `MorphOverride`.

| Time (s) | Linear weight key |
| ---: | --- |
| 0 | `[0.75, 0.125]` |
| 0.5 | `[0.25, 0.875]` |
| 1 | `[0.5, 0.25]` |

## cameras_lights.gltf

Each attachment has a dedicated scene node. `Marker` carries one triangle.

| Node | Projection or light type | Source values |
| --- | --- | --- |
| `Perspective` | Perspective | `yfov=0.75`, `aspectRatio=1.5`, `znear=0.125`, `zfar=64` |
| `Orthographic` | Orthographic | `xmag=3`, `ymag=2`, `znear=0.25`, `zfar=32` |
| `Sun` | Directional | Color `[1, 0.75, 0.5]`, intensity `2` |
| `Point` | Point | Color `[0.25, 0.5, 1]`, intensity `16`, range `6` |
| `Spot` | Spot | Color `[0.5, 1, 0.25]`, intensity `32`, range `12`, inner angle `0.125`, outer angle `0.5` |

Camera and cone angles are radians. The directional intensity is in lux, and the point and spot
intensities are in candela. Orthographic magnifications are half extents.

## materials.gltf and pixel.png

`LayeredSample` uses the metallic-roughness `Layered` material. `UnlitSample` uses `Unlit` with
base color `[0.375, 0.625, 0.875, 1]`. Both meshes have `TEXCOORD_0` and `TEXCOORD_1`.
All slots use the same 1×1 RGBA8 image containing `[64, 128, 240, 192]`.

`Layered` has base color `[0.75, 0.5, 0.25, 1]`, metallic `0.25`, roughness `0.625`, normal
scale `0.75`, and occlusion strength `0.625`. Its emissive factor `[0.25, 0.5, 0.75]` and strength
`3.5` yield `[0.875, 1.75, 2.625]` before texture sampling. Clearcoat factor, roughness, and normal
scale are `0.625`, `0.375`, and `0.5`. Sheen color is `[0.125, 0.375, 0.625]` and sheen roughness
is `0.5`.

For slot `i` below, `KHR_texture_transform` sets offset `[i/32, -i/64]`, scale
`[1 + i/16, 1 - i/32]`, and rotation `i/32` radians for even `i` and `-i/32` for odd `i`.

| Slot `i` | Texture | Base UV set | Override | Effective UV set |
| ---: | --- | ---: | ---: | ---: |
| 1 | `Layered.baseColorTexture` | 0 | 1 | 1 |
| 2 | `metallicRoughnessTexture` | 1 | 0 | 0 |
| 3 | `normalTexture` | 1 | 0 | 0 |
| 4 | `occlusionTexture` | 1 | | 1 |
| 5 | `emissiveTexture` | 0 | 1 | 1 |
| 6 | `clearcoatTexture` | 1 | 0 | 0 |
| 7 | `clearcoatRoughnessTexture` | 0 | 1 | 1 |
| 8 | `clearcoatNormalTexture` | 1 | 0 | 0 |
| 9 | `sheenColorTexture` | 0 | 1 | 1 |
| 10 | `sheenRoughnessTexture` | 1 | 0 | 0 |
| 11 | `Unlit.baseColorTexture` | 1 | | 1 |

## packed_joints.gltf

`PackedPanel` adapts Nara's Panel delivery fixture under `MIT OR Apache-2.0`. The panel retains
the four source positions, skin palette `[Tip, Root]`, and inverse binds, with the four-byte
`UNSIGNED_BYTE VEC4` joint rows stored in a 16-byte view that omits `byteStride`.
[Panel source](../baozi/mod.rs)

| Source vertices | Joint rows | Weight rows |
| --- | --- | --- |
| 0 and 1 (bottom edge) | `[1, 0, 0, 0]` | `[1, 0, 0, 0]` |
| 2 and 3 (top edge) | `[0, 1, 0, 0]` | `[0.75, 0.25, 0, 0]` |

The `Tip` bind translation is `[0, 0.25, 0]`. Its inverse bind translates by `[0, -0.25, 0]`,
and the `Root` inverse bind is identity. The other authored fixtures and PNG also use
Nara's `MIT OR Apache-2.0` license. [MIT](../../../../../LICENSE-MIT)
· [Apache-2.0](../../../../../LICENSE-APACHE)

## Source validation

Khronos glTF Validator `2.0.0-dev.3.10` reported zero errors across the five models. The upstream
GLB has one `NODE_SKINNED_MESH_NON_ROOT` warning. The morph tangents and the unlit mesh's first UV
set each produce one informational diagnostic. The morph tangents exercise delta import, and
`TEXCOORD_0` keeps the UV set numbering consecutive on the unlit mesh.
