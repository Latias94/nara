# Kinetic Field Lab

A procedural proving ground for Nara's 3D gameplay systems. The scene builds its meshes,
markings, skinned cloth and audio loop at startup without loading an asset pack.

```powershell
cargo +1.100.0 run --locked --example character_physics_showcase --no-default-features --features dev-3d
```

| Key | Action |
| --- | --- |
| `1`–`5` | View the arena, pose lab, course and courtyard, acoustic booth, or buggy |
| Arrow keys, `Q` / `E` | Orbit and zoom the selected view |
| `R` | Release the moving test dummy or reset it upright |
| `B` | Drop or lift the courtyard barrier |
| `L` | Move the microphone between its clear and obstructed stations |
| `M` | Start or stop the spatial pulse. Interactive sessions start muted. |
| `W` / `S`, `A` / `D` | Drive forward or in reverse and steer the buggy |
| `Space`, `V` | Apply the handbrake or return the buggy to the starting line |

The mint line on the courtyard follows the rover's actual waypoints. The baffle's meter
shows the smoothed audio occlusion factor, and the dashed signal marks the test ray.
Both remain active while the audio indicator reads `[M] AUDIO: MUTED`.
The interactive loop starts only when you press `M`. The verification run starts it on the mock
mixer to measure occlusion, attenuation and cutoff.

## Vulkan verification

```powershell
$env:WGPU_BACKEND = 'vulkan'
cargo +1.100.0 run --locked --example character_physics_showcase --no-default-features --features dev-3d -- --verify
```

Verification advances one fixed tick per frame. It checks FABRIK tracking and link lengths,
tests the scarf against matched no-wind and no-collider controls, then measures ragdoll
velocity inheritance, plinth contact, settling, and teleport reset. The buggy must drive,
turn and bear load on the ramps. The rover must leave its original route, wait for the
affected navigation tiles to rebuild, and reach its goal without crossing the barrier.
The acoustic probe must agree with a 3D physics wall ray while the playing voice smoothly
changes gain and low-pass cutoff in both directions.

The verifier reads back five distinct 1280×720 PBR views in memory using one staging
buffer allocated before warm-up. It asserts zero render-frame buffer or texture
allocations after warm-up. Pass `--output-dir <path>` to save those views. Without that
option no capture files are written.
