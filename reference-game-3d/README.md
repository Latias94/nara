# Relay Vault

Guide a maintenance robot through a sealed relay vault. Jump the low ridge, collect the amber
power cell, and fire a pulse or activate the gate terminal to release the hinged gate. Follow the green floor lights through
the gate to the exit.

| Control | Action |
| --- | --- |
| **WASD**, **arrows**, left stick or D-pad | Move |
| **Space** or South | Jump |
| **E**, right trigger or right shoulder | Fire the relay pulse after collecting the power cell |
| **F**, West or click **Activate relay** | Use the world terminal after collecting the power cell |
| **Esc** or Start | Pause or resume |
| **R** or North | Restart the run |
| **F3** | Open developer controls, including navigation geometry and active routes (build with `--features debug-hud`) |

South confirms the focused terminal or menu button. Pause blocks gameplay and terminal input.
Touch controls use the lower-left corner for movement and the lower-right corner for fire.

## Play from the repository

From the repository root, cook the vault lighting scene, its work-light prefab, the authored GLB,
navigation, audio, and the Fret HUD and terminal before running the game.

```text
cargo run --locked -p nara_cli --bin nara -- build cook reference-game-3d --trusted
cargo run --locked --manifest-path reference-game-3d/Cargo.toml -- --project reference-game-3d
```

`--project <dir>` opens `<dir>/.nara/derived/cook/game.npak`. `--archive <game.npak>` opens an explicit
archive. By default the executable opens `game.npak` beside itself, regardless of the working
directory. Builds with `source` enabled can fall back to the development project. On Linux,
install the [desktop audio build dependencies](../README.md#linux-dependencies).

### Snapshot Play

The editor builds with `--features editor-play` and launches with `--editor-play <snapshot.scene.ron>`.
Snapshot Play cooks the edited scene, expands project prefabs, and bakes navigation against the
snapshot. Models, textures, audio, and Fret UI load through the importers from `assets/`, so new files with sidecars
are available on the next launch without an archive.

Use `--project <dir>` to select the project explicitly. Otherwise the game searches
`NARA_PROJECT_ROOT`, the snapshot's parent directories,
the working directory, and its `reference-game-3d` subdirectory, in that order. When supplied,
`--archive <game.npak>` also provides a last-resort project location via its parent directories.
The snapshot scene and baked navigation take priority, then the project owns all products of
each source it registers. An explicit archive supplies products whose source IDs are absent
from the project.

## Export and verify

```text
cargo run --locked -p nara_cli --bin nara -- build export reference-game-3d --out relay-vault-dist --trusted
```

Run the exported `relay-vault` (`relay-vault.exe` on Windows) from any working directory. The
verification modes print the opened archive's absolute path and BLAKE3 hash.

For WebGPU, add `--target web` to the export command and serve the output over HTTPS or localhost.
The browser fetches `assets.manifest` (`NMAN` v1), then streams the content-addressed boot pack
containing the initial scene and the roots in `[delivery].boot_assets`. Those roots include the
pilot model, cooked UI documents (`NUID`), navigation, audio cues, and both music streams. The
desktop archive carries the same explicit startup asset list.
Plain HTTP GET works without Range support or cross-origin isolation.

- `--verify-replay` records the complete fixed-step route and verifies it in a fresh simulation.
- `--verify-3d` drives Idle, Run, and Jump, verifies the visor morph and footstep markers, and
  checks the cooked patrol, pulse particles, objective mask, and steady GPU allocations.
- `--verify-audio` runs both packaged streams on the mock mixer and checks pause, crossfade,
  footsteps, listener rotation, bar timing, material transmission, and overlapping room sends.
  It prints one JSON record for the 256-request burst, including measured voice peaks, limiter
  counters, dialogue protection, music timing error, and duplicate starts after five replayed ticks.
- `--verify-window` verifies the screen HUD intercepts clicks, a collider blocks the terminal from
  receiving clicks, and stale input is discarded on surface retirement. A gamepad confirmation
  and a fresh click each release the gate in separate runs. It then waits for eight consecutive
  presentations with no new GPU buffers or textures.

## Engine paths

The pilot uses a Baozi-cooked joint palette, multiple PBR materials, and an animation graph
with Idle, Run, and Jump states. The renderer uses 8× anisotropic sampling on the mipmapped
albedo, HDR image-based lighting, cascaded directional and local shadows, 4× MSAA, and bloom
with ACES tone mapping. The spring-arm camera sweeps a sphere against solid geometry. GTAO and
height fog give the deck depth, while a floor decal marks the relay and a depth-tested mask drives
the objective outline.

The model spawner assembles the rig, materials, and animation targets from the cooked model.
With a mounted archive and `DefaultPlugins`, a game can request and spawn the same model in two lines.

```rust
use nara::prelude::*;

let model = world.resource_mut::<AssetServer>().load_id::<ModelAsset>(robot_id)?;
let robot = world.spawn(ModelScene3d::new(model)).id();
```

After the hierarchy is available, call `ModelAnimations::named` to look up authored clips for
the graph. The pilot drives its state from the same grounded and running values used by the game.
Run markers trigger a spatial footstep cue, and the cooked skin carries the animated visor morph.
The lighting scene mounts a work-light prefab and overrides its intensity and position.

The character controller queries triangle-mesh and convex geometry on fixed ticks. A CCD
projectile triggers the relay through the shared collision event stream and releases a revolute
joint. An oriented camera supplies the spatial audio listener. The Vorbis and Opus music tracks
are four-bar resident stems in the cooked NAMX score. On a gate change the director fades
between them for 650 ms starting at the next 120 BPM bar. The charged transition also plays a
relay stinger. Pausing suspends the master bus. The gameplay bus feeds SFX and the vault reverb
return. Voice ducks BGM before the ProductionSafe master limiter (−1 dBFS, 5 ms lookahead).

The maintenance drone follows Polyanya routes over the cooked `vault.nav3d.ron` surface. Its patrol
stays on the near side of the movable gate and routes around the static maintenance station.

To regenerate the original game assets, run `python reference-game-3d/tools/generate_assets.py`
with FFmpeg available on `PATH`.
