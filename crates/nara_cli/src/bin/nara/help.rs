pub(super) const REPLAY: &str =
    "Compare deterministic replay logs or run a project against a recorded log.

Usage: nara replay compare <expected.json> <actual.json> [options]
       nara replay run [project | --project <dir>] --trusted --log <expected.json> [options] [-- <game args>]

Comparison options include --tier <bit-exact|tolerance>, --tolerance <name=eps>,
--default-tolerance <eps>, --event-tick-window <ticks>, and --json.
Run options include --bin <name>, --features <list>, --release, and --wasm <module.wasm>.
Wasm replay requires Node.js and matching wasm-bindgen tooling.
Example: nara replay run --trusted --log replay.json --bin headless
";

pub(super) fn subcommand(name: &str) -> Option<&'static str> {
    Some(match name {
        "new" => "Create a desktop-ready 2D or 3D starter from a Nara checkout.

Usage: nara new <destination> --nara-checkout <path> [--template <2d|3d>] [--package <name>] [--json]

The package name defaults to the destination's directory name. The template defaults to 2d.
Example: nara new beacon --nara-checkout ../nara --template 3d
",
        "ui" => "Compile a self-contained Fret source document into an embeddable Fret image.

Usage: nara ui compile <in.fret> --out <out.fretb> [--check]

--check verifies the existing image byte for byte and leaves it untouched.
Example: nara ui compile ui/hud.fret --out=ui/hud.fretb
",
        "check" => "Validate the project manifest, asset sidecars, and delivery roots.

Usage: nara check [project | --project <dir>] [--fix-sidecars] [--json]

The project defaults to the current directory. --fix-sidecars creates missing sidecars,
reports their UUIDs, and identifies assets that need an explicit importer.
Example: nara check --json
",
        "inspect" => "Read project, asset, scene, spatial, and component data.

Usage: nara inspect export-profile [project | --project <dir>] [--preset <name>] [--target <host|web>] [--json]
       nara inspect [project | --project <dir>] [--scene <path|uuid> | --asset <path|uuid> | --schema-example <type>] [--json]
       nara inspect [project | --project <dir>] [--scene <path|uuid>] (--spatial-digest | --spatial-query <json-or-path>)

With no selector, returns project metadata and the asset inventory. Spatial reports use JSON.
Example: nara inspect --scene main.scene.ron --spatial-digest
",
        "schema" => "Read the cached component schemas, or build and run nara_schema to refresh them.

Usage: nara schema [project | --project <dir>] [--trusted] [--json]

Stdout is the raw schema catalog by default. --json adds the status and diagnostics envelope.
Example: nara schema --trusted --json
",
        "play" => "Build and run the default or selected game binary with the project's Cargo defaults.

Usage: nara play [project | --project <dir>] --trusted [--bin <name>] [--features <list>] [--release] [-- <game args>]

Example: nara play --trusted --features desktop -- --fullscreen
",
        "dev" => "Build and run the project from source assets in its own directory.

Usage: nara dev [project | --project <dir>] --trusted [--bin <name>] [--features <list>] [--release] [-- <game args>]

Requires the project's source Cargo feature. Enables desktop and hot-reload when defined.
This command executes local project code. Press Ctrl+C to stop the game.
Example: nara dev ../beacon --trusted --features debug-tools
",
        "replay" => REPLAY,
        "verify" => "Run static scene, gameplay, performance, or runtime budget checks.

Usage: nara verify [project | --project <dir>] [--suite <static|gameplay|perf|all|budget>] [--scene <path|uuid>] [--json]
       nara verify [project | --project <dir>] --budget [--budget-report <snapshot-or-trace.json> | --trusted [--helper <path>]] [--strict] [--json]

Gameplay uses --log <expected.json> or replay.json in the project directory.
Perf limits: --max-entities, --max-assets, --max-source-bytes, --max-archive-bytes,
--max-cooked-products, --max-draw-calls, --max-frame-ns, --baseline-draw-calls.
Runtime budget limits: --max-vram-mb, --max-steady-gpu-allocs, --max-frame-p95-ms,
--max-entities, --max-resident-assets. --budget-file <json|ron> overrides [verify.budget].
In [verify.budget], max_frame_ms limits the maximum captured frame time, max_frame_p95_ms
limits runtime p95, and max_vram_mb uses MiB. max_entities applies to both checks.
The helper is selected by --helper, NARA_SHOT_BIN, a sibling nara-shot, or PATH.
--strict requires a report with zero skipped component rows and dependencies.
--trace-out <path> writes an annotated trace. Use --trusted to run project code or a helper.
Example: nara verify --budget --budget-report budget.json --max-entities 250
",
        "mcp" => "Serve project tools over newline-delimited MCP JSON-RPC on stdin and stdout.

Usage: nara mcp serve [project | --project <dir>] [--trusted] [--editor-ipc]

--trusted enables tools that can run project code or publish assets. --editor-ipc also enables
private editor tools and requires --trusted.
Example: nara mcp serve
",
        #[cfg(feature = "delivery")]
        "migrate-camera" => "Stage unified camera scene, prefab, animation and timeline sources.

Usage: nara migrate-camera [project | --project <dir>] --out <new directory> [--json]

Run migrate-spatial first for projects with retired transforms. Use a new directory outside
the asset scan. Review the staged files before applying them and recooking.
Example: nara migrate-camera --out camera-updates --json
",
        #[cfg(feature = "delivery")]
        "migrate-spatial" => "Stage Wave 98 scene, prefab, and property animation source updates.

Usage: nara migrate-spatial [project | --project <dir>] --out <new directory> [--depth-target <entity UUID>]... [--json]

Stage outside the scanned asset root or in an ignored directory. Outputs contain changed sources
at their paths relative to the project. Review the batch before applying it and recooking.
The command resolves source bindings and validates original clips against animation graphs.
Use --depth-target for source entities bound to painter depth tracks in game code.
Migrate legacy timelines separately with TimelineSource::migrate_spatial_tracks.
",
        #[cfg(feature = "delivery")]
        "cook" => "Cook runtime assets into .nara/game.npak and publish the segmented asset manifest.

Usage: nara cook [project | --project <dir>] [--trusted] [--json]

--trusted permits Schema refresh. Cook reads asset sidecars. Use check --fix-sidecars to
create missing ones.
Example: nara cook --trusted
",
        #[cfg(feature = "delivery")]
        "export" => "Build a release executable or static WebGPU site in a new output directory.

Usage: nara export [project | --project <dir>] --out <directory> --trusted [--preset <name>] [--target <host|web>] [--force] [--unlocked] [--json]

Select a named preset or use delivery.default_preset. An explicit target must agree with the preset.
Without a preset, the target defaults to host. Cargo defaults are disabled.
Preset features replace the base list. Web packs accept max_segment_mib from 1 to 512.
Texture profiles accept default, rgba8, bc, bc7, etc2 or astc. Audio profiles accept default,
pcm, vorbis or opus and require matching clips. Feature tags reach project importers.
Inspect the selection with nara inspect export-profile --preset <name> --json.
Export uses Cargo --locked. --unlocked permits Cargo to update the lockfile.
--force reimports all sources without using the incremental import cache.
Example: nara export --target web --out dist-web --trusted --force
",
        #[cfg(feature = "delivery")]
        "shot" => "Capture a cooked scene through the version-matched GPU helper.

Usage: nara shot [project | --project <dir>] --out <image.png> [--scene <path|uuid>] [--archive <file> | --cook [--trusted]]
       [--helper <path>] [--timeout-secs <seconds>] [--json]

Capture options: --width, --height, --steps, --frames, --fixed-dt-ms, --camera-2d, --camera-3d,
--camera, --default-light, --backend, --color-conversion, --require-gi.
--require-gi makes missing or degraded GI contributions fail the capture.
--aov <3d.depth|3d.normal|entity_id> writes a separate attachment for each requested layer.
--probe <zfight|missing_mat|luma_hist> includes visual measurements in the report.
Repeat --camera, --aov, or --probe to request several views, layers, or measurements.
--compare and its tolerance flags compare a baseline PNG.
--camera-2d x,y[:zoom] (e.g. 0,0:2)
--camera-3d px,py,pz:tx,ty,tz[:fov_deg] (e.g. 5,4,6:0,1,0:45)
--camera <uuid|name|2d:x,y[:zoom]|3d:px,py,pz:tx,ty,tz[:fov_deg]>
Example: nara shot --scene main.scene.ron --out shot.png --cook --trusted
",
        #[cfg(feature = "delivery")]
        "bake-lighting" => "Bake diffuse lighting from Cook into authored scene copies.

Usage: nara bake-lighting [project | --project <dir>] [--scene <path|uuid>] [--samples <n>] [--bounces <n>]
       [--atlas-size <n>] [--output-dir <dir>] [--mode <indirect|static|mixed-shadowmask>]
       [--directional] [--include-direct] [--pin-baked] [--dry-run] [--json]

Outputs default to <assets>/baked-lighting. --dry-run computes coverage without writing files.
Indirect mode bakes bounce lighting and retains live lights. Static mode strips baked lights
when all their render layers are covered. --include-direct selects static mode.
Mixed-shadowmask mode bakes static shadow visibility and retains live lights.
--directional stores signed L1 directional lightmaps.
--pin-baked keeps the published snapshot eligible for Cook after its inputs change.
List an existing baked UUID in [delivery].pinned_baked_scenes to pin that snapshot.
Example: nara bake-lighting --scene main.scene.ron --dry-run --json
",
        _ => return None,
    })
}
