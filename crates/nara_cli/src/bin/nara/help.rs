pub(super) const GLOBAL: &str = "
Global options (before or after a command, up to --)
  --project <dir> (default .)  --trusted  --deny-warnings  -q/--quiet  -v/--verbose
  --message-format human|short|json|json-lines  --json  --color auto|always|never
  -h/--help  -V/--version
Exit codes: 0 success, 1 domain failure, 2 usage, 3 trust, resource or tool failure.
";
pub(super) const COMMANDS: &[(&str,&str)] = &[
("new", "nara new <destination> --nara-checkout <path> [--package <name>] [--template 2d|3d]"),
("check", "nara check [project] [--all|--assets|--scenes|--shaders|--ui|--schemas] [--fix [--dry-run]] [--max-diagnostics <N>] [--deny-warnings]
    --fix creates missing sidecars safely without masking unmatched orphans. Preview changes with --fix --dry-run."),
("build", "nara build [cook] [project] [--trusted]
  nara build export [project] [--out <dir>] --trusted [--preset <name>] [--target host|web] [--force] [--unlocked]
  nara build bake-lighting [project] [--scene <path|uuid>] [--samples <N>] [--bounces <N>] [--atlas-size <N>] [--output-dir <dir>] [--mode indirect|static|mixed-shadowmask] [--directional] [--include-direct] [--pin-baked] [--dry-run]
  nara build ui <in.fret> --out <out.fretb> [--check]
  nara build codegen [project] [--check] [--editor-ipc <dir>]"),
("clean", "nara clean [project] [--cache] [--cook] [--rebuild] [--run] [--trash] [--local] [--all] [--shared-cache] [--gpu-cache] [--dry-run]
    Defaults to cleaning .nara/derived/ while preserving .nara/local/, active locks, and pending WALs."),
("codegen", "nara codegen [project] [--check] [--editor-ipc <dir>]"),
("run", "nara run [project] --trusted [--mode windowed|offscreen|headless] [--source|--cooked] [--supervised] [--bin <name>] [--features <list>] [--release] [-- <game args>]"),
("verify", "nara verify gameplay [project] --trusted [--log <expected.json>] [--bin <name>] [--features <list>] [--release]
  nara verify perf [project] [--scene <path|uuid>] [--max-entities N] [--max-assets N] [--max-source-bytes N] [--max-archive-bytes N] [--max-cooked-products N] [--helper <path>] [--max-draw-calls N] [--max-frame-ns N] [--baseline-draw-calls N]
  nara verify budget [project] (--budget-report <path> | --trusted [--helper <path>]) [--budget-file <path>] [--max-vram-mb N] [--max-steady-gpu-allocs N] [--max-frame-p95-ms N] [--max-entities N] [--max-resident-assets N] [--trace-out <path>] [--strict] [--scene <scene>]
  nara verify all [project] --trusted [gameplay and perf options] [--budget]
  nara verify replay compare <expected.json> <actual.json> [replay options]
  nara verify replay run [project] --trusted --log <expected.json> [--wasm <module.wasm> | --bin <name> --features <list> --release] [replay options] [-- <game args>]
    Native resumable run --mode regression|reconstruction --drive batch|per-tick|host-frame --continue-ticks N
    --tier bit-exact|tolerance  --tolerance name[unit]=eps  --default-tolerance eps  --event-tick-window ticks"),
("session", "nara session start [project] --trusted [run options]
  nara session <status|pause|resume|stop> [project]
  nara session rebuild [project] [--mode regression|reconstruction] [--drive batch|per-tick|host-frame] [--replay <path>] [--target-tick N] [--binary <name>] [--release]
  nara session step [project] [--ticks N]
  nara session observe [project] --view <view> [--filter <json>]
  nara session run [project] --op <step_fixed|step_until|host_frame|input|action> [--ticks N] [--payload <json>]
    Pass operation fields as a JSON object. For step_until, --ticks sets max_ticks.
  nara session patch [project] --op <field_write|multi_mesh_write|field_revert|lookup_op> --payload <json>
  nara session sync [project] --stage <observed|applied|presented> [--path <path>...] [--timeout-ms N]
  nara session checkpoint [project] --op <capabilities|capture|rollback|drop> [--checkpoint-id N]
  nara session events [project] [--since N] [--limit N] [--channel <channel>]"),
("capture", "nara capture [project] (--offline | --session <id>) --out <image.png> [--scene <path|uuid>] [--archive <path.npak> | --cook [--trusted]] [--helper <path>] [--timeout-secs <seconds>]
    --width, --height, --steps, --frames, --fixed-dt-ms, --camera-3d, --camera-2d, --camera,
    --aov, --probe, --default-light, --require-gi, --color-conversion, --backend, --compare,
    --channel-tolerance, --max-channel-diff, --max-mean-abs-error, --max-outlier-ratio
  nara capture [project] --ui-preview <file.fret> --out <image.png> [--width <px>] [--height <px>] [--scale <factor>] [--helper <path>] [--timeout-secs <seconds>]
    Preview the first exported component by name (default 640 x 360 at scale 1)."),
("find", "nara find [api|prelude|capabilities|shader-abi|fret|cookbook|actions|explain] [query] [--limit N]"),
("explain", "nara explain <code>"),
("inspect", "nara inspect project [project]
  nara inspect scene [project] <scene>
  nara inspect asset [project] <asset>
  nara inspect space [project] (--digest | --query <json-or-path>) [--scene <scene>]
    3D query kinds include route_clearance (waypoints) and camera_sightline (target_entity).
  nara inspect schema [project] [status | refresh --trusted | example <component_type>]
  nara inspect export-profile [project] [--preset <name>] [--target host|web]"),
("asset", "nara asset probe <path> [--max-ram-mb N]
  nara asset plan <path> [--target-height <meters>] [--max-ram-mb N]
  nara asset sprite-slice <source> (--cols N --rows N | --cell-width N --cell-height N | --alpha-islands) [--dry-run] [--overwrite] [--output <path>]
    Choose exactly one of the three mutually exclusive slicing modes.
  nara asset sprite-atlas <source_dir> [--padding N] [--extrude N] [--max-size N] [--allow-rotation] [--dry-run] [--overwrite] [--output <path>]
  nara asset <mv|cp> <source> <destination> [--dry-run] [--overwrite] [--editor-ipc <dir>]
  nara asset apply <asset> [--dry-run] [--overwrite] [--settings <ron-or-path>] [--target-height <meters>] [--editor-ipc <dir>]
  nara asset recover [project] [--editor-ipc <dir>]
  nara asset shader-scaffold <2d|3d|post|ui>"),
("mcp", "nara mcp serve [project] [--trusted] [--editor-ipc]"),
("migrate", "nara migrate <spatial|camera> [project] --out <new-dir> [--depth-target <uuid>]..."),
];
pub(super) fn subcommand(name: &str) -> Option<&'static str> {
    COMMANDS
        .iter()
        .find(|(verb, _)| *verb == name)
        .map(|(_, usage)| *usage)
}
pub(super) fn usage() -> String {
    format!(
        "Nara project workflow\n\nUsage:\n  {}\n{}",
        COMMANDS
            .iter()
            .map(|(_, s)| *s)
            .collect::<Vec<_>>()
            .join("\n  "),
        GLOBAL
    )
}
