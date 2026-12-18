# Volumetric Cloud Lab

Cloud Lab is a single-view sky studio built with Nara's public rendering and UI APIs.
Its morphology and light transport experiments were inspired by
[lovisdotio/cloud-lab](https://github.com/lovisdotio/cloud-lab) (MIT).
The Rust generators, WGSL kernels and Fret interface are independent implementations.
All 3D noise is generated locally on the GPU.

```sh
cargo run --release --locked --example cloud_lab --no-default-features --features desktop-winit,render-3d,debug-hud
```

## Studio

| Input | Effect |
| --- | --- |
| Left drag | Orbit the focus, aim the sun in Sun mode or look around in Fly mode |
| Right drag / wheel | Aim the sun in any mode / ease toward a new zoom distance |
| WASD, Q/E, Shift | Move horizontally and forward/back along the view, descend/ascend, boost |
| 1–8 | Cumulus, cumulonimbus, cirrus, lenticular, mammatus, stratocumulus, supercell, sea |
| F1, F2, Shift+F3, F4–F7 | Alpine, Silver, Dawn, Gold, Ember, Storm, Moon |
| F3 / H | Toggle Nara metrics / toggle studio controls |
| N / Space / R | Advance the seed, freeze or resume the flow, restore initial settings |
| I / X / C | Cycle inspection stages, cut at the central Z plane, compare with the composite |

Try pausing a supercell and rotating the sun. The density stays fixed while the light
cache and the coarse bounce field update. Compare from Composite starts with the
ellipsoids on the left. Cycle through distance contours, voxels, erosion, shadows and
scattering to see which pass introduces a feature.

## Rendering

The example registers its own L4 view pass for `RENDER_3D`. It owns the volume
textures, two history images and the camera model. It writes linear HDR to the scene
attachment for Nara's bloom and ACES passes. All volume kernels use 4 × 4 × 4
workgroups and filterable RGBA8 storage. The screen kernel uses 8 × 8 workgroups.

| Resource | Extent | Updated when |
| --- | --- | --- |
| Tileable gradient and cellular noise | 64³ | GPU resources are initialized |
| Smooth ellipsoid union, encoded as 0.5 + 0.5 × signed distance | 112 × 80 × 112 | Family or seed changes |
| Density, height, erosion mask and base | 160 × 112 × 160 | Scaffold or simulation time changes |
| Sun, sky, ground visibility and illuminated mass | 96 × 72 × 96 | Density or sunlight changes |
| Neighbour radiance | 32 × 24 × 32 | Visibility or palette changes |
| Linear RGBA16F history | Full viewport, double buffered | Every frame |

## Reproducible runs

Append `-- --verify --output-dir captures` to the launch command for four HUD-free
1280 × 720 PNGs. Each shot uses 24 fixed-time samples. Verification checks luma
percentiles, chroma, pairwise RGB differences and steady GPU allocations after eight
warmup frames. Use `-- --bench 1280 720 120` for animated timing. The shared
`--bench --resolution 1280x720 --frames 120` syntax works too.

Rebuild after editing the HUD with
`cargo run --locked -p nara_ui --features fret-authoring --example rebuild_fretb -- --write`.
Run the same command with `--check` to check the compiled image.

Two optional native GPU tests complement the gallery shots. Set
`CLOUD_LAB_HUD_CAPTURE` to a PNG file in an existing directory and
`CLOUD_LAB_REVIEW_DIR` to a directory for the family and inspection previews.
Run `cargo test --locked --example cloud_lab --no-default-features --features desktop-winit,render-3d,debug-hud -- --ignored`.
The HUD test clicks the mounted Sea button and checks the resulting family.
The preview test keeps one renderer alive across all switches with allocation checks enabled.
