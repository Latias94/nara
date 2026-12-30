# Night Relay

Fly through a dark relay station, collect three amber power cells in each sector, and reach the
extraction gate before time runs out. Walls block the courier and red patrol drones drain its shields.
The gate turns green when it has power. Clearing Sector 1 opens Sector 2 and plays its arrival cue.

Fly with **WASD**, the **arrow keys**, the **left stick**, or the **D-pad**. **R**, **Enter**, and
the controller's **West** button restart the sector. **Esc** and **Start** pause or resume the
round. The HUD shows the bindings for the most recently used device.

The title screen offers a new run, sector selection, and settings. Continue launches Sector 2
after its unlock. Settings are also available from Pause and include volume, display mode, visual
effects, vibration intensity, reduced camera motion, keyboard and controller bindings, and the
pilot's callsign. Use the shoulders to move between controls and the D-pad to navigate. South
confirms and East cancels by default. Switch **Use east button to confirm** to exchange them.
The preview and capture instructions follow the active controller layout. The desktop game
stores its settings and progress save slots as `{hash}.slot.nsav` containers under the platform's
`night-relay/saves/` user data directory.

## Desktop

From the project directory, run the Winit/WGPU game with audio and the in-game HUD.
Linux builds require the [desktop audio and gamepad build dependencies](../README.md#linux-dependencies).

```sh
cd reference-game
cargo run --features desktop,hot-reload
```

Add `-- --verify-first-present` to exit successfully after the primary window presents a frame with
both world sprites and HUD glyphs. The probe requests exit if that evidence has not arrived within
15 seconds.
Use `-- --verify-gameplay` to fly the packaged arena's route to the first power cell and wait
for the resulting HUD to present before exiting.

The `hot-reload` feature enables the development `source` feature. For source loading without a
watcher, use `--features source,desktop`. Development launchers
can set `NARA_PROJECT_ROOT` to a project directory containing `nara.toml` and `assets` when they
cannot set the process working directory. Launches from the repository root also find its checked
`reference-game` child directory.

## Standalone export

Run `nara export -p reference-game --out <directory> --trusted` from the repository root. Export
builds the game with `--release --no-default-features --features desktop` and cooks both sectors,
their expanded prefabs, images, tileset, courier and power-cell animations, gate material and
shader, `arrival.wav`, and the callsign fallback fonts with their license into `game.npak`.
The packaged game opens that archive beside its executable. It can launch from any working
directory with the executable and archive together. Run `--verify-first-present` for a native smoke.
Development-capable binaries also prefer a sibling `game.npak` on normal launch. `--editor-play`
always uses development sources.

Run `game --verify-r1 <save-dir>` with the exported executable and a fresh disposable save
directory. The game flies the Sector 1 route in its native window, waits for Sector 2 to present,
and checks that the previous scene's entities and decorations were retired. It requires the
authored arrival clip to reach `Playing` with `audio_output=Device` and a nonzero arrival mix peak.
The `NIGHT_RELAY_R1` line reports those observations and the `r1-verification.nsav` round trip.
Both original smoke flags run with in-memory progress.

Run `game --verify-r2 <save-dir>` for a full replay in a fresh disposable save directory. The
probe takes a patrol hit to exercise camera shake, restarts, clears both sectors, and reads both
clear times back from `r2-verification.nsav`. `NIGHT_RELAY_R2` reports the device audio peak,
presented animation and effects, merged Sector 2 walls, and the visible sector fade through its
completion. The probe requires eight consecutive Sector 2 presentations with tiles, a moving
camera, bloom, additive particles, and zero explicit Nara texture and buffer creations. Buffer
uploads are reported separately.

Run `game --verify-r3 <save-dir>` from any working directory with the exported executable and a
fresh disposable save directory. The probe starts on the title screen and exercises the settings
menu, Bloom toggle, scrolling, rebinding, callsign composition and cancellation, pause and resume,
retry, and the two-sector campaign through presented frames. It checks settings and progress on
disk and reports rumble requests, consecutive steady presentations with zero texture and buffer
creations, and buffer uploads in the `NIGHT_RELAY_R3` line.

Run `game --verify-dw9-input <save-dir>` with a fresh directory to drive 24 steps through
physical gamepad input events on a GPU-backed offscreen window. Set `NARA_DW9_SCREENSHOT`
to a PNG path to save the Settings frame after rebinding Restart and exchanging Confirm and
Cancel. The `NIGHT_RELAY_DW9_INPUT` receipt includes input counts, modal isolation, focus
restoration, layout changes, and save recovery.

### Callsign font provenance

The title-screen flow uses Fira Sans followed by bundled Noto Sans SC and JP subsets totaling
79,212 bytes. The subsets cover the verification callsigns, hiragana, and katakana. Other CJK
characters may display missing glyphs. The settings editor, IME preedit, and HUD share this fallback
order. Development and standalone builds resolve the same asset IDs. `[delivery].assets` includes
both fonts and their license in Cook.

FontTools 4.61.1 generated both static OpenType subsets from the pinned upstream files using
`python -m fontTools.subset`, `--name-IDs=*`, and the Unicode selections below. The font metadata
retains the upstream copyright notice, © 2014–2021 Adobe.
[Pinned Noto CJK revision](https://github.com/notofonts/noto-cjk/tree/523d033d6cb47f4a80c58a35753646f5c3608a78)
[Bundled license](assets/fonts/NOTO-OFL.txt)

| Subset | Upstream path | `--unicodes` |
| --- | --- | --- |
| `NotoSansSC-Callsign.otf` | `Sans/SubsetOTF/SC/NotoSansSC-Regular.otf` | `U+4E2D,U+591C,U+661F,U+7EE7,U+822A,U+8DEF,U+95F4,U+98DE` |
| `NotoSansJP-Callsign.otf` | `Sans/SubsetOTF/JP/NotoSansJP-Regular.otf` | `U+3000-3002,U+3041-3096,U+3099-309F,U+30A0-30FF,U+20BB7` |

## Scene and Editor Play

The editor opens `assets/night-relay.scene.ron` by default. The runtime finds it and
`assets/sector-2.scene.ron` by their stable `.meta` IDs under the development project's `assets`
directory or in the cooked archive.
Edit the courier spawn, wall shapes, cell and gate positions, patrol placement, or the
`Round rules` entity. World coordinates use +Y up. The arena
needs one `Pilot`, one `ExtractionGate`, three `PowerCell` roles, and three `PatrolDrone` roles,
all on root entities with circular colliders. Cell and drone orders must each cover 1 through 3.
A drone's authored position is its starting position, and moving it shifts the entire patrol.

The three cells share `assets/power-cell.prefab.ron`. Each instance adds its own `PowerCell` role
and order, overrides its position, and inherits the shared color, texture, collider, and starting
rotation. Move source assets with their `.meta` sidecars so the scene, prefab, and texture IDs
continue to resolve. The gate uses `gate.mat2d.ron` and `gate.2d.wgsl` to demonstrate live changes
to a sprite material and its shader.

The courier's `idle` and `thrust` clips use `courier.flipbook.ron` and `courier.png`.
`cell-breathe.anim.ron` animates the shared prefab's `Transform.scale.x` and `Transform.scale.y`.
Sector 2's `TilemapSource` and `relay-deck.tileset.ron` describe the floor and outer wall colliders.
Each sector declares its camera through `CameraSource`. The desktop game adds the follow rig,
shield impact shake, courier tail and pickup particles, gate tween, bloom, and sector fade.

With `hot-reload`, the game watches the project `assets` directory and validates the active scene
and asset changes together. Invalid edits leave the last good scene, pixels, material, and round
in place. A valid reload keeps the current timer, shields, collected cells, and pilot position.
New round rules and the authored pilot spawn take effect on restart. The watcher rescans and
validates the active scene's dependencies after a coalesced change, then publishes the revision
for the next frame. Paused Play also presents live asset changes.

Play can open a temporary snapshot while reading assets from the original project. At launch the
game compares the effective snapshot to the expanded saved scene by entity UUID. Added or
removed rows, name and hierarchy edits, and edited component fields in the snapshot stay pinned.
Unedited fields follow saves and prefab changes on disk. A snapshot for another document, or one
without a readable baseline at launch, owns the scene rows for that Play session. Textures and
materials still follow their project assets. Play keeps progress in memory and leaves the snapshot
and project assets on disk as supplied by the editor and watcher.

The editor builds with `editor-play` and launches `game --editor-play <scene-path>` with
`NARA_DEV_CHANNEL_ADDR`. It delivers the
one-use authentication token through stdin before closing the pipe. The game announces Ready on
`nara.control` after the first frame with world sprites and HUD, then acknowledges Pause, Step,
and Resume when the runtime applies them. A step advances one fixed tick while paused.
`nara.telemetry` carries timing samples, and the Console streams ordinary game output. The game
retires when the channel disconnects. The supervisor owns process termination.

Set `NARA_RELOAD_TRACE=1` for measurement. Each changed revision emits `NIGHT_RELAY_RELOAD` with
its application and native presentation frame indices, plus scene, image, material, audio,
tileset, and animation changes.
Measure from a source save to receipt of this line after the matching game frame presents.

## Headless

The `simulation` feature uses the same game plugin and checks the same authored assets with exact
fixed ticks and mock audio. The stress replay checks wall collision, shield depletion, restart,
and a complete Sector 1 escape. Repeated runs compare their results for deterministic behavior.
The headless test suite also exercises the asynchronous switch, Sector 2 autoplay, and a full
Sector 2 clear after restarting from saved progress in a temporary directory.

```sh
cd reference-game
cargo run --features simulation,source --bin headless -- --stress 8
```

## Project CLI

Run these from the repository root with the Nara CLI on `PATH`.

```sh
nara check -p reference-game
nara asset schema-refresh -p reference-game --trusted
nara run --source -p reference-game --trusted
nara run -p reference-game --trusted --bin headless -- --stress 8
```

The `nara_schema` target builds with the default `schema` feature and exports `RunRules`, the four
arena roles, and `AudioClipSource`. It also builds with `--no-default-features --features schema`.
`GamePlugin` applies the scene's rules to the timer, flight speed, and shield count. `nara.toml`
supplies project metadata to the CLI.
