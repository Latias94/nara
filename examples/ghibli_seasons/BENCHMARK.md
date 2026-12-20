# Fixed-hardware comparisons

Run each series on one adapter, for example an RTX 3060 Ti or RTX 4090. Use the same
release binary, driver, backend, power settings and background workload for both sides.
Keep dynamic resolution off. Record the revision alongside the reports. Repeat in reverse
order to check for drift. Compare each card against its own baseline.

```text
ghibli_seasons --bench --resolution 1920x1080 --quality high --season spring --time noon --shot panorama --frames 300 --json-report baseline.json
ghibli_seasons --bench --resolution 1920x1080 --quality high --season spring --time noon --shot panorama --frames 300 --ab-disable water --json-report water-off.json
```

Repeat with `clouds`, `reflection`, `shadows`, `tree-shadows` and `post` individually. The
`reflection` switch keeps the pond and river surfaces. The `tree-shadows` switch keeps
the trees visible and leaves other shadow casters enabled. Use repeated or comma-separated
`--ab-disable` values to study interactions. Water excludes the pond, river surfaces and planar
reflection while retaining the hydrology field. Post removes TAA and jitter, bloom, depth of
field, color grading, painterly and ink. HDR output mapping and lighting remain active.

Check the scenario, adapter, backend, driver, build profile, extent, tier and frame counts
before comparing runs. The profile label follows debug assertions. The reported extent is
the last measured primary image. With dynamic resolution enabled, the warmup count also
includes discarded frames after resizing.

Frame intervals cover one offscreen step from update through submission completion. They
exclude camera commands, readback and file I/O. P50 averages the two middle samples for even
counts. P95 and P99 use nearest rank. Counts above 16.7 and 33.3 ms are strictly greater than
those thresholds. CPU work ends at submission. GPU time comes from timestamp queries and is
null when unavailable. CPU and GPU medians can overlap. Present is null without a swapchain.
Creation totals count calls tracked by Nara on measured frames, excluding driver internals.

Set `NARA_RENDER_STATS=1` with `--bench` to print available GPU pass durations and shadow
cascade statistics for the last measured frame. These per-target diagnostics are separate
from the run-wide JSON medians. Submission-wide passes have no target.

For visual verification, use `ghibli_seasons --verify --output-dir shots --json-report verify.json`.
The verification workload includes accumulation, settling and seasonal scrubs. Compare it only
with another verification run. `tideport --verify --out shots` writes `tideport-benchmark.json`
beside the three captures, with 16 warmup frames followed by eight measured frames per view.

For an exact image check, use `nara-shot diff actual.png golden.png --out-diff diff.png --json`.
The heatmap shows all changes, including those under the mismatch threshold. To set independent
limits, append `--min-ssim 0.985 --max-mae 0.02 --max-mismatch-ratio 0.01 --channel-tolerance 4`.
The PSNR field is null for identical images, representing positive infinity.
