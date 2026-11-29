# Fret HUD on Nara

This standalone example draws a Fret HUD directly over a Nara PBR scene. Fret uses Nara's WGPU
device and queue and records into the final color attachment with `LoadOp::Load`. The host submits
world rendering and the HUD together. The menu mode uses the same overlay with zero world cameras.

## Run from the Nara checkout

Use Rust 1.95. The separate Cargo workspace resolves one crates.io `wgpu 30.0.2` and uses Nara's
vendored Winit. The default example graph omits Fret's native host and Nara's built-in UI renderer.

```powershell
$env:CARGO_BUILD_JOBS = '1'
$env:CARGO_TARGET_DIR = Join-Path (Get-Location) 'target'
$manifest = 'examples/fret-bridge/Cargo.toml'
cargo run --locked --manifest-path $manifest
```

- Select **Pulse** to rotate the model and **Reset** to restore its starting pose. Tab and the
  D-pad move focus. Enter or the South button activates the focused control.
- Pass `--features native-devices` before `--` to use the system audio sink and gamepad provider.
  Pulse plays a short sound and requests a light rumble on the controller that activated it.
  Windows and Linux use Gilrs for compatible controllers. On macOS, GameController uses
  CoreHaptics on controllers that report a supported haptic locality. Physical macOS motor
  output still needs hardware sign-off.
- Pass `-- --menu` to open the HUD without the scene. Pass `-- --template path/to/hud.fret` to
  watch and reload an editable copy of `assets/hud.fret` as it changes.
- Focus **Callsign** to edit text. The bridge publishes Fret's IME area after the matching frame
  presents. The bundled font subset covers the CJK characters used by the example probe.

## Verification

```powershell
cargo nextest run --locked --manifest-path $manifest
cargo tree --locked --manifest-path $manifest --invert wgpu --depth 1
$env:WGPU_BACKEND = 'dx12' # Repeat with 'vulkan' on Windows.
cargo run --locked --manifest-path $manifest -- --verify-gpu
cargo run --locked --manifest-path $manifest -- --verify-window
cargo run --locked --manifest-path $manifest -- --verify-window --menu
cargo run --locked --manifest-path $manifest --features stock-ui -- --verify-window
```

The GPU probe reads back PBR and menu frames and verifies that scene geometry occludes a
world-space panel using Nara's reverse-Z depth. The window probe exercises the scheduled input
path with a synthetic seat. Keep the window visible and focused so the operating system can
maintain composition. The probe checks UI and gameplay actions, cursor layers, CJK composition
and the candidate area, steady rendering, audio submission, and the targeted rumble request.
Native IME candidate selection, audible output, and motor response require their respective
platform input methods and devices.
