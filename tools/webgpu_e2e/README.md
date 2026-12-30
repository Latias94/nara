# WebGPU browser qualification

Run from a Nara checkout with Python 3.9+, Node 22+, Rust 1.100.0 with the
`wasm32-unknown-unknown` target, and the `wasm-bindgen` CLI version in `Cargo.lock`.
Use Edge, Chrome, or Chromium with hardware WebGPU. The runner checks standard
install locations and `PATH`. Set `--browser` or `NARA_WEBGPU_BROWSER` to choose
an executable.

```text
python tools/webgpu_e2e/qualify.py --scenarios all --artifacts-dir ../webgpu-artifacts --scratch-dir ../webgpu-scratch
```

Select `first_game`, `multi_wasm`, `waves_10b_10e`, `wave11`, `font_phase0`, `dw5_wt` or
`dw5_ws_fallback` individually or as a comma-separated list. The CLI and native
fixture builds honor `CARGO_TARGET_DIR`. The web fixture
exports share a target directory in scratch, overridable with
`NARA_WEBGPU_E2E_TARGET_DIR`. `--keep-scratch` retains generated projects,
exported sites, and raw browser stderr logs. The build cache persists across runs.

Each run prints a new artifact directory under `--artifacts-dir`. Its name starts
with the selected browser's executable stem, `auto` for browser discovery, or an
explicit `--run-label` such as `edge` or `chrome`. A unique suffix keeps repeated
and concurrent runs separate. Each directory holds that run's scenario PNGs and
JSON reports, including reports for browser failures. The 2D input and 3D grade
comparisons also write `_before.png` images. Wave 11 writes `_before.png`,
`_after.png`, and `_ior1.png` alongside its final PNG.

## Browser policy and reports

The runner uses `nara build export --target web --trusted`. Node serves each export over
plain HTTP on an ephemeral IPv4 loopback port. The page runs without cross-origin
isolation. CDP records request URLs and fails HTTP(S) requests outside the fixture's
origin, WebSocket connections, and failed page loads. Only DW5 admits the native
helper's exact loopback endpoint, including its port and transport scheme. The JSON report includes
`networkRequests` and `externalRequests`.

The browser starts with standard headless flags and its default sandbox and WebGPU
policy. Use the following opt-ins for diagnostics. The report's `launchOverrides`
object records each effective setting. `wave11` rejects all overrides. Its passing
report has `browserSandbox: true` and the other three settings `false`.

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
- `font_phase0` boots `full-3d` with `SegmentBudgetConfig::wasm_standard()` and a
  cooked boot pack. It rejects OPFS root access and COOP/COEP response headers.
  The generator copies the callsign Noto Sans SC and JP subsets, JetBrains
  Mono, Fira Sans and Inter Variable into the temporary project. Its build script
  compiles the two Fret components before Wasm startup. Both draw lists must
  use SC, JP and Mono without missing glyphs. The title switches from Fira Sans
  to Inter Variable on both panels. Resolved face signatures, draw list revisions
  and title pixels must all change.
- The left MTSDF HUD uses explicit gamma, a 14 px inline Enter prompt, prewarm
  and one new raster per prepare. Frame zero must report `WorkQuota`. The right
  panel uses depth-tested world UI with quantized density and linear coverage
  before tone mapping. CDP captures `webgpu_font_phase0_before.png` when both
  static panels settle in `ja-JP`, switches to `zh-Hans` and captures
  `webgpu_font_phase0.png` by frame 144. Both images must show contrasting
  strokes inside each panel. The report includes `font_phase0` (also exposed as
  `window.__naraWebgpuTelemetry`) and `state.gpu.frames` with per-surface work,
  draw list revisions, preserved font namespaces and GPU completion receipts.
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
- `wave11` renders a 3D prism gallery next to a live 2D particle and skinning panel.
  Both use the same hardware device with a `16` sampled texture / `16` sampler /
  `8` storage buffer per-stage limit and `4` bind groups. The harness checks actual
  velocity, SSR, TAA, CSM, transmission and skinned draws, the eight-sample Halton
  sequence, consecutive TAA history subresources, and three distinct shadow layers.
  GPU receipts only come from command buffers submitted on the canvas device. The
  harness also checks the local fog upload, cookie atlas entry, and clustered point
  and area light indices. The audit gate verifies froxel injection, lighting,
  integration, and composite in that submitted execution order. The fixture selects direct 3D draws
  so the MultiMesh3d indexed instance count is visible without involving indirect
  3D culling. The harness enables copy-source usage on the 2D indirect buffer and
  reads the same args that the 2D draw consumed in that GPU submission.
- Wave 11 frames 47 and 48 straddle the exact 10,000 m rebase. Both PNGs come from
  presented, engine-verified submissions. The check requires the same absolute camera
  pose, preserved jitter and TAA history, no camera cut, and at most one mean absolute
  RGB and luma level of change in the 3D viewport. The 2D panel continues to animate.
  Frame 72 uses an IOR of 1.0. The final frame uses 1.55 with the same 3D pose and
  jitter sample. The crystal must move both warm and cool bars horizontally, and
  a color swap at fixed bar positions fails. The guard region outside it must stay
  unchanged within tolerance. The lower 2D panel must also show particle motion
  between the rebase and final frames.
- The versioned `wave11` report section summarizes the binding budget, GPU draw
  counts, particle and instance ranges, rebase and pixel statistics. The 65 steady
  frames must allocate no new render buffers or textures according to both Nara's
  counters and browser `GPUDevice` calls. The harness rechecks browser allocations after
  draining the queue. `totalBuffers` still includes the mandatory
  4-byte engine submission-proof buffer created on each frame. The harness allocates
  a single particle readback buffer during warmup and reuses it after that.

## Live rollback

Both DW5 cases run a native Rust arena and a Wasm arena. The helper prints a fresh
ticket, certificate hash and bound URL to its parent. Closing its stdin requests
shutdown. The ticket stays out of the reports. Chromium must support pinned
WebTransport and dedicated workers. CDP enables the worker runtime and network
domains before releasing each worker.

- `dw5_wt` rejects a wrong pin, then rejects an invalid ticket with the correct
  pin, then connects using the correct pair.
- `dw5_ws_fallback` rejects an invalid WebSocket ticket. In the next connection
  Reelback tries WebTransport with a wrong pin and falls back to WebSocket on
  the same port. Both failed workers must detach and their weak handles must expire.
- A trusted click unlocks audio. The fixed simulation emits the same pickup on
  the speculative step and its replay. The report checks physical starts and the
  duration and count of audible bursts in consumed stereo buffers. A single
  pre-gesture audio recovery request is reported separately.
- The client sends six speculative inputs ahead of the host. Switching to another
  tab releases the host at frame 174. It settles those inputs while hidden. On
  foreground, the client installs the portable cut at frame 180 and checks its
  digest before continuing. After resync, one tick of client input delay lets both
  peers commit tick 359 without an extra simulation step. Final canonical digests
  and cumulative prefixes must agree.

Each live scenario writes `before-correction.png`, `after-correction.png` and
`after-resync.png` in its own artifact subdirectory. Compare `native`, `phases`,
`workers`, `visibility` and `state.audio` in the JSON report.

## Retained exports

Re-run a retained export directly with the same checks. For a live scenario append
`--host PATH_TO_DW5_HOST` using the executable in the native target's debug directory.

```text
node tools/webgpu_e2e/browser_cdp.mjs --dir EXPORT --scenario SCENARIO --screenshot IMAGE.png --report REPORT.json --scratch-dir SCRATCH
```
