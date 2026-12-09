# WebGPU browser qualification

Run from a Nara checkout with Python 3.9+, Node 22+, Rust 1.97.1 with the
`wasm32-unknown-unknown` target, and the `wasm-bindgen` CLI version in `Cargo.lock`.
Use Edge, Chrome, or Chromium with hardware WebGPU. The runner checks standard
install locations and `PATH`. Set `--browser` or `NARA_WEBGPU_BROWSER` to choose
an executable.

```text
python tools/webgpu_e2e/qualify.py --scenarios all --artifacts-dir ../webgpu-artifacts --scratch-dir ../webgpu-scratch
```

Select `first_game`, `multi_wasm`, or `waves_10b_10e` individually or as a
comma-separated list. The CLI build honors `CARGO_TARGET_DIR`. The fixture
exports share a target directory in scratch, overridable with
`NARA_WEBGPU_E2E_TARGET_DIR`. `--keep-scratch` retains generated projects,
exported sites, and raw browser stderr logs. The build cache persists across runs.

Each run prints a new artifact directory under `--artifacts-dir`. Its name starts
with the selected browser's executable stem, `auto` for browser discovery, or an
explicit `--run-label` such as `edge` or `chrome`. A unique suffix keeps repeated
and concurrent runs separate. Each directory holds that run's scenario PNGs and
JSON reports, including reports for browser failures. The 2D input and 3D grade
comparisons also write `_before.png` images.

## Browser policy and reports

The runner uses `nara export --target web --trusted`. Node serves each export over
plain HTTP on an ephemeral IPv4 loopback port. The page runs without cross-origin
isolation. CDP records request URLs and fails any HTTP or HTTPS request outside
the fixture's origin. The JSON report includes `networkRequests` and `externalRequests`.

The browser starts with standard headless flags and its default sandbox and WebGPU
policy. Use the following opt-ins for diagnostics. The report's `launchOverrides`
object records each effective setting.

| Set to `1` | Effective launch override |
| --- | --- |
| `NARA_WEBGPU_NO_SANDBOX` | `--no-sandbox` |
| `NARA_WEBGPU_DISABLE_GPU_SANDBOX` | `--disable-gpu-sandbox` |
| `NARA_WEBGPU_IGNORE_GPU_BLOCKLIST` | `--ignore-gpu-blocklist` |
| `NARA_WEBGPU_UNSAFE` | `--enable-unsafe-webgpu` |
| `NARA_WEBGPU_DIAGNOSTIC_FLAGS` | All three GPU overrides |

Set `NARA_WEBGPU_EXPECT_ADAPTER` to match a substring of the canvas adapter's
WebGPU vendor, architecture, device, or description. A visible mismatch fails
qualification. When Chromium hides the model and the visible fields cannot match
the expectation, the report records `model-redacted` and `adapterModelVerified: false`.
`compositorRenderer` records Chromium's compositor renderer for context. Browser
failure reports redact local paths and DevTools ports. The browser profile and
raw stderr log are created in the scratch directory used by the run.

## Scenario checks

- `first_game` uses the desktop example's `configure` function. It checks the
  tilemap and HUD pixels, then clicks the canvas and holds `KeyD` until the player
  hits the wall and the AudioWorklet consumes non-silent audio.
- `multi_wasm` checks the boot module, the companion Wasm result, the exact
  entry and successful return of `nara_segmented_start`, and a `206 Partial Content`
  response for the boot pack.
- `waves_10b_10e` renders a coastal scene from two distinct camera trajectories.
  At frame 30 only the left camera cuts. The host submits frames 29–30 and 49–50
  in pairs on live animation ticks. The report includes camera matrices and the
  cloud resolve uniform and texture bindings, with history checks for each view
  across both overlaps. Steady frames exercise all three ocean cascades and the
  four particle compute entry points. The harness copies the live particle
  indirect args and both exposure texels into a diagnostic buffer in the same
  submission.
- The 3D screenshots use presented, engine-verified submissions 64 and 65 and
  the same fixed simulation tick. The ungraded baseline is compared with the
  left-only `AfterBloom` grade. `leftBaselineDelta` must be at least 8 RGB levels
  and `rightBaselineDelta` at most 1.5, each measured against its own half of the
  baseline. After the screenshots, the lighting steps from 16.1 to 22.0 solar
  hours at frame 66. The report gives each view's measured EV and exposure gain
  at frames 64, 66, and 100, including the EV change after the step.

Re-run a retained export directly with the same checks.

```text
node tools/webgpu_e2e/browser_cdp.mjs --dir EXPORT --scenario SCENARIO --screenshot IMAGE.png --report REPORT.json --scratch-dir SCRATCH
```
