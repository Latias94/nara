# WebGPU browser qualification

Run from a Nara checkout with Python 3.9+, Node 22+, Rust 1.97.1 with the
`wasm32-unknown-unknown` target, and the `wasm-bindgen` CLI version in `Cargo.lock`.
Use an Edge, Chrome, or Chromium installation with hardware WebGPU. The runner
checks standard install locations and `PATH`. Set `--browser` or
`NARA_WEBGPU_BROWSER` to choose an executable.

```text
python tools/webgpu_e2e/qualify.py --scenarios all --artifacts-dir ../webgpu-artifacts --scratch-dir ../webgpu-scratch
```

Select `first_game`, `multi_wasm`, or `waves_10b_10e` individually or as a
comma-separated list. The CLI build honors `CARGO_TARGET_DIR`. The fixture
exports share a target directory in scratch, overridable with
`NARA_WEBGPU_E2E_TARGET_DIR`. `--keep-scratch` retains the generated projects and
their exported sites for inspection. The shared build cache is kept across runs.

The Python runner uses the shipping `nara export --target web --trusted`
workflow. Node serves each export on an ephemeral IPv4 loopback port and tests
the page over plain HTTP without cross-origin isolation. Set
`NARA_WEBGPU_EXPECT_ADAPTER` to a substring of the required GPU name when
qualifying a particular machine. On a host sandbox that prevents nested Chromium
renderer sandboxing, set `NARA_WEBGPU_NO_SANDBOX=1` for these trusted local fixtures.

- `first_game` runs the example's unchanged gameplay, HUD, and pickup audio.
  It checks the tilemap and HUD pixels, then clicks the canvas and holds `KeyD`
  until the player hits the wall and the AudioWorklet consumes non-silent audio.
- `multi_wasm` checks the installed boot module, exact ordering of the guest and
  game initialization, and a `206 Partial Content` response for the boot pack.
- `waves_10b_10e` renders the same coast from two moving cameras. It verifies
  GPU work for exposure, clouds, three ocean cascades, foam, particles, and
  foliage. The browser canvas host drives the normal renderer on live animation
  ticks and submits two full frames in one tick at the camera cut (29–30) and
  again in steady state (49–50). The test checks both views' camera and cloud
  history while their prior submission is still pending. It compares an initial
  ungraded image with the live left-only AfterBloom grade.

Each scenario writes a PNG and a JSON report. The reports include adapter
information and limits, GPU frame counts, HTTP transfers, pixel metrics, and
any page or WebGPU failures. The 2D input and 3D grade checks also write an
initial `_before.png` image. Re-run a retained export directly with
`node tools/webgpu_e2e/browser_cdp.mjs --dir EXPORT --scenario SCENARIO --screenshot IMAGE.png --report REPORT.json`.
