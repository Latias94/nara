# Relay Vault

Guide a maintenance robot through a sealed relay vault. Jump the low ridge, collect the amber
power cell, and fire a pulse to release the hinged gate. Follow the green floor lights through
the gate to the exit.

| Control | Action |
| --- | --- |
| **WASD** or **arrows** | Move |
| **Space** | Jump |
| **E** | Fire the relay pulse after collecting the power cell |
| **Esc** | Pause or resume |
| **R** | Restart the run |

## Play from the repository

From the repository root, cook the vault lighting scene, its work-light prefab, the authored GLB, music, and cue before running the game.

```text
cargo run --locked -p nara_project --features baozi-importer -- cook reference-game-3d --trusted
cargo run --locked --manifest-path reference-game-3d/Cargo.toml
```

On Linux, install the [desktop audio build dependencies](../README.md#linux-dependencies). Use
`-- --archive <game.npak>` to select a different cooked archive.

## Export and verify

```text
cargo run --locked -p nara_project --features baozi-importer -- export reference-game-3d --out relay-vault-dist --trusted
```

Run `relay-vault` (`relay-vault.exe` on Windows) from the export directory. The binary loads
`game.npak` beside itself. The export uses cooked products and the standalone runtime.

- `--verify-replay` records the complete fixed-step route and verifies it in a fresh simulation.
- `--verify-3d` drives the rig through Idle, Run, and Jump, reads back the GPU output, and checks
  steady frames for zero new GPU textures and buffers.
- `--verify-audio` runs both packaged streams on the mock mixer and checks pause, crossfade,
  and the effect of rotating the 3D listener.
- `--verify-window` uses the native game runner and exits after eight qualifying presentations.

## Engine paths

The pilot uses a Baozi-cooked joint palette, multiple PBR materials, and an animation graph
with Idle, Run, and Jump states. The renderer uses 8× anisotropic sampling on the mipmapped
albedo, HDR image-based lighting, cascaded directional and local shadows, 4× MSAA, and bloom
with ACES tone mapping.

The model spawner assembles the rig, materials, and animation targets from the cooked model.
With a mounted archive and `DefaultPlugins`, a game can request and spawn the same model in two lines.

```rust
use nara::{asset::model::ModelAsset, prelude::*};

let model = world.resource_mut::<AssetServer>().load_id::<ModelAsset>(robot_id)?;
let robot = world.spawn(ModelScene3d::new(model)).id();
```

After the hierarchy is available, call `ModelAnimations::named` to look up authored clips for
the graph. The pilot drives its state from the same grounded and running values used by the game.
The lighting scene mounts a work-light prefab and overrides its intensity and position.

The character controller queries triangle-mesh and convex geometry on fixed ticks. A CCD
projectile triggers the relay through the shared collision event stream and releases a revolute
joint. An oriented camera supplies the spatial audio listener. The Vorbis and Opus music tracks
crossfade when the gate opens, and pausing suspends the master bus.

To regenerate the original game assets, run `python reference-game-3d/tools/generate_assets.py`
with FFmpeg available on `PATH`.
