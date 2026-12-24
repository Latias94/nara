use std::{collections::BTreeSet, ffi::OsString, ops::Deref, path::PathBuf, time::Duration};

use nara_dev_protocol::visual_verification::CaptureSettings;

pub const HELP: &str = "\
Capture a cooked Nara scene or Fret UI to PNG without opening a window.

Usage: nara-shot --archive <path.npak> --out <image.png> [options]
       nara-shot --ui-preview <file.fret> --out <image.png> [--project <dir>] [--summary-only] [--json]
                 [--width <px>] [--height <px>] [--scale <factor>] [--max-nodes <n>] [--backend <name>]
                 Defaults to 640 x 360 at scale 1 with up to 512 nodes.
       nara-shot --budget --json [--strict] [--archive <path.npak>] [--scene <path|uuid>] [options]
       nara-shot diff <actual.png> <golden.png> [--out-diff diff.png] [--json]
                      [--min-ssim N] [--max-mae N] [--max-mismatch-ratio N] [--channel-tolerance N]
                                    Diff defaults to exact RGBA equality. MAE and ratios use 0..1.
  --budget                          Sample offscreen runtime budgets after warmup.
                                    Uses .nara/game.npak and 20 samples by default. --frames overrides.
  --strict                          Reject blank or corrupt PNGs. In budget mode reject skipped components or dependencies.
  --scene <uuid|archive-path>       Select a scene. Omit for a single-scene archive.
  --width <px> --height <px>        Target dimensions (default 1280 x 720).
  --steps <n> --frames <n>          Fixed steps and render frames (default 1 each).
  --fixed-dt-ms <ms>                Fixed timestep (default 1/60 second).
  --camera <uuid|name|override>     Repeat for independent views in argument order.
                                   Overrides are 2d:x,y[:zoom] and 3d:eye:target[:fov_deg].
  --camera-3d <px,py,pz:tx,ty,tz[:fov_deg]>
  --camera-2d <x,y[:zoom]>           Single-view override.
  --aov <3d.depth|3d.normal|entity_id>
  --probe <zfight|missing_mat|luma_hist>
  --default-light                   Add neutral light to an unlit 3D scene.
  --require-gi                      Fail capture on GI degradation or inactive SSCS/DDGI requested by a lit view.
  --color-conversion <srgb-straight|srgb-opaque>
  --backend <auto|dx12|vulkan|metal|gl>
  --compare <ref.png>                Compare the first view. Requires a --max-* budget.
  --channel-tolerance <u8>           Per-channel threshold for counting outliers (default 2).
  --max-channel-diff <u8>
  --max-mean-abs-error <0..255>
  --max-outlier-ratio <0..1>
  --json                            Write a versioned JSON report with per-view GI status to stdout.
  -h, --help                        Print this message.
  -V, --version                     Print the executable version.
";

#[derive(Debug)]
pub enum Command {
    Help,
    Version,
    UiPreview(UiPreviewArgs),
    Diff(crate::diff_cli::Options),
    Capture(Box<Options>, PathBuf),
    Budget(Box<Options>, bool),
}

#[derive(Debug)]
pub struct Options {
    pub archive: PathBuf,
    pub scene: Option<String>,
    settings: CaptureSettings,
}

impl Options {
    pub fn fixed_dt(&self) -> Duration {
        Duration::from_nanos(self.fixed_dt_ns())
    }
}

impl Deref for Options {
    type Target = CaptureSettings;

    fn deref(&self) -> &Self::Target {
        &self.settings
    }
}

#[derive(Debug)]
pub struct UiPreviewArgs {
    pub file: PathBuf,
    pub project: Option<PathBuf>,
    pub out: PathBuf,
    pub options: nara_dev_capture::UiPreviewOptions,
    pub summary_only: bool,
}

fn preview(arguments: Vec<OsString>) -> Result<Command, String> {
    let (mut file, mut project, mut out) = (None, None, None);
    let mut options = nara_dev_capture::UiPreviewOptions::default();
    let mut settings = CaptureSettings::default();
    let mut seen = BTreeSet::new();
    let mut args = arguments.into_iter();
    while let Some(arg) = args.next() {
        let flag = arg.to_str().ok_or("expected a UTF-8 option")?;
        if !seen.insert(arg.clone()) {
            return Err(format!("repeated option {flag}"));
        }
        if matches!(flag, "--json" | "--summary-only") {
            continue;
        }
        if flag == "--backend" {
            settings.parse_option(flag, &mut args)?;
            options.backend = crate::capture::backends(settings.backend);
            continue;
        }
        let value = args
            .next()
            .filter(|v| !v.is_empty() && !v.as_encoded_bytes().starts_with(b"--"))
            .ok_or_else(|| format!("missing value for {flag}"))?;
        let invalid = || format!("invalid value for {flag}");
        match flag {
            "--ui-preview" => file = Some(value.into()),
            "--out" => out = Some(value.into()),
            "--project" => project = Some(value.into()),
            "--width" => options.width = value.to_string_lossy().parse().map_err(|_| invalid())?,
            "--height" => {
                options.height = value.to_string_lossy().parse().map_err(|_| invalid())?
            }
            "--scale" => {
                options.scale_factor = value.to_string_lossy().parse().map_err(|_| invalid())?
            }
            "--max-nodes" => {
                options.max_nodes = value.to_string_lossy().parse().map_err(|_| invalid())?
            }
            _ => return Err(format!("unexpected UI preview option {flag}")),
        }
    }
    nara_dev_protocol::ui_inspect::preview_extent(
        options.width,
        options.height,
        options.scale_factor,
    )?;
    let file: PathBuf = file.ok_or("expected --ui-preview <file.fret>")?;
    let out: PathBuf = out.ok_or("UI preview requires --out <image.png>")?;
    if file.extension().is_none_or(|e| e != "fret")
        || out
            .extension()
            .is_none_or(|e| !e.eq_ignore_ascii_case("png"))
    {
        return Err("expected a .fret input and PNG output".into());
    }
    Ok(Command::UiPreview(UiPreviewArgs {
        file,
        summary_only: seen.contains(std::ffi::OsStr::new("--summary-only")),
        project,
        out,
        options,
    }))
}

pub fn parse(arguments: Vec<OsString>) -> Result<Command, String> {
    if arguments.first().is_some_and(|arg| arg == "diff") {
        if arguments.len() == 2 && (arguments[1] == "--help" || arguments[1] == "-h") {
            return Ok(Command::Help);
        }
        return crate::diff_cli::parse(arguments.into_iter().skip(1)).map(Command::Diff);
    }
    if let [only] = arguments.as_slice() {
        match only.to_str() {
            Some("--version" | "-V") => return Ok(Command::Version),
            Some("--help" | "-h") => return Ok(Command::Help),
            _ => {}
        }
    }
    if arguments.iter().any(|arg| arg == "--ui-preview") {
        return preview(arguments);
    }
    let (mut archive, mut out, mut scene) = (None, None, None);
    let mut settings = CaptureSettings::default();
    let mut budget = false;
    let mut seen = BTreeSet::new();
    let mut arguments = arguments.into_iter();
    while let Some(option) = arguments.next() {
        let flag = option
            .into_string()
            .map_err(|_| "expected a UTF-8 capture option")?;
        if !CaptureSettings::is_repeatable(&flag) && !seen.insert(flag.clone()) {
            return Err(format!("repeated option {flag}"));
        }
        match flag.as_str() {
            "--json" => continue,
            "--budget" => budget = true,
            "--archive" | "--out" | "--scene" => {
                let value = arguments
                    .next()
                    .filter(|value| {
                        !value.is_empty() && !value.as_encoded_bytes().starts_with(b"--")
                    })
                    .ok_or_else(|| format!("missing value for {flag}"))?;
                match flag.as_str() {
                    "--archive" => archive = Some(value.into()),
                    "--out" => out = Some(value.into()),
                    _ => {
                        scene = Some(
                            value
                                .into_string()
                                .map_err(|_| "--scene requires a UTF-8 value")?,
                        )
                    }
                }
            }
            _ => settings.parse_option(&flag, &mut arguments)?,
        }
    }
    if budget && !seen.contains("--frames") {
        settings.frames = 20;
    }
    settings
        .validate_request(None, out.as_deref(), budget)
        .map_err(|e| e.to_string())?;
    if budget {
        let strict = settings.strict;
        if !seen.contains("--json") {
            return Err("--budget requires --json".into());
        }
        return Ok(Command::Budget(
            Box::new(Options {
                archive: archive.unwrap_or_else(|| PathBuf::from(".nara/game.npak")),
                scene,
                settings,
            }),
            strict,
        ));
    }
    Ok(Command::Capture(
        Box::new(Options {
            archive: archive.ok_or("capture requires --archive <path.npak>")?,
            scene,
            settings,
        }),
        out.ok_or("capture requires --out <image.png>")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(options: &[&str]) -> Result<Command, String> {
        parse(
            ["--archive", "scene.npak", "--out", "shot.png"]
                .into_iter()
                .chain(options.iter().copied())
                .map(Into::into)
                .collect(),
        )
    }

    #[test]
    fn preview_has_its_own_defaults_and_limits() {
        let parse_preview = |extra: &[&str]| {
            parse(
                ["--ui-preview", "root.fret", "--out", "ui.png"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(Into::into)
                    .collect(),
            )
        };
        let Command::UiPreview(args) =
            parse_preview(&["--backend", "vulkan", "--max-nodes", "0"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            (
                args.options.width,
                args.options.height,
                args.options.scale_factor,
                args.options.max_nodes
            ),
            (640, 360, 1., 0)
        );
        assert!(args.options.backend.is_some());
        for bad in ["inf", "NaN", "4.1", "0.24"] {
            assert!(parse_preview(&["--scale", bad]).is_err());
        }
        assert!(parse_preview(&["--width", "8193"]).is_err());
        assert!(parse_preview(&["--width", "8192", "--scale", "0.25"]).is_ok());
        assert!(parse_preview(&["--archive", "scene.npak"]).is_err());
    }

    #[test]
    fn strict_is_supported_for_png_and_budget() {
        assert!(
            matches!(capture(&["--strict"]), Ok(Command::Capture(options, _)) if options.strict)
        );
        assert!(matches!(
            parse(["--budget", "--json", "--strict"].map(Into::into).into()),
            Ok(Command::Budget(_, true))
        ));
        assert!(capture(&["--strict", "--strict"]).is_err());
    }

    #[test]
    fn defaults_and_bounds() {
        let Command::Capture(options, _) = capture(&[]).unwrap() else {
            panic!("expected capture")
        };
        assert_eq!(
            (options.width, options.height, options.steps, options.frames),
            (1280, 720, 1, 1)
        );
        assert_eq!(options.fixed_dt(), nara::app::FixedTime::DEFAULT_TIMESTEP);
        for args in [
            ["--width", "0"],
            ["--height", "4097"],
            ["--steps", "10001"],
            ["--frames", "0"],
            ["--fixed-dt-ms", "NaN"],
            ["--max-outlier-ratio", "0.1"],
            ["--color-conversion", "srgb-premultiplied"],
        ] {
            assert!(capture(&args).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn camera_overrides_validate_coordinates_projection_and_exclusivity() {
        for args in [
            ["--camera-2d", "inf,3"],
            ["--camera-2d", "1,2:0"],
            ["--camera-2d", "1,2:1e-40"],
            ["--camera-3d", "1,2,3:1,2,3"],
            ["--camera-3d", "1,2,3:0,0,0:171"],
        ] {
            assert!(capture(&args).is_err(), "accepted {args:?}");
        }
        assert!(capture(&["--camera-2d", "0,0", "--camera-3d", "0,1,0:0,0,0"]).is_err());
        assert!(capture(&["--camera-3d", "0,1,0:0,0,0"]).is_ok());
    }

    #[test]
    fn comparisons_require_an_explicit_maximum() {
        assert!(capture(&["--compare", "ref.png"]).is_err());
        assert!(capture(&["--compare", "ref.png", "--channel-tolerance", "2"]).is_err());
        assert!(capture(&["--compare", "ref.png", "--max-channel-diff", "0"]).is_ok());
    }

    #[test]
    fn require_gi_applies_only_to_png_captures() {
        let Command::Capture(options, _) = capture(&["--require-gi"]).unwrap() else {
            panic!("expected capture");
        };
        assert!(options.require_gi);
        assert!(capture(&["--require-gi", "--require-gi"]).is_err());
        assert!(
            parse(
                ["--budget", "--json", "--require-gi"]
                    .map(Into::into)
                    .to_vec()
            )
            .is_err()
        );
    }

    #[test]
    fn repeatable_settings_survive_helper_argument_forwarding() {
        use nara_dev_protocol::visual_verification::{Aov, VisualProbe};

        let Command::Capture(options, _) = capture(&[
            "--camera",
            "Main Camera",
            "--camera",
            "2d:10,20",
            "--camera",
            "3d:0,1,2:0,0,0:45",
            "--aov",
            "3d.depth",
            "--aov",
            "3d.depth",
            "--aov",
            "entity_id",
            "--probe",
            "zfight",
            "--probe",
            "luma_hist",
            "--fixed-dt-ms",
            "7.5",
        ])
        .unwrap() else {
            panic!("expected capture");
        };
        let mut args = ["--archive", "scene.npak", "--out", "shot.png"]
            .map(OsString::from)
            .to_vec();
        options.append_arguments(&mut args, None);
        let Command::Capture(forwarded, _) = parse(args).unwrap() else {
            panic!("expected capture");
        };
        assert_eq!(
            forwarded
                .cameras
                .iter()
                .map(|camera| camera.argument())
                .collect::<Vec<_>>(),
            ["name:Main Camera", "2d:10,20:1", "3d:0,1,2:0,0,0:45",]
        );
        assert_eq!(forwarded.aovs, BTreeSet::from([Aov::Depth, Aov::EntityId]));
        assert_eq!(
            forwarded.probes,
            BTreeSet::from([VisualProbe::Zfight, VisualProbe::LumaHist])
        );
        assert_eq!(forwarded.fixed_dt_ns(), 7_500_000);
        assert!(capture(&["--camera", "Main Camera", "--camera-2d", "0,0"]).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn all_generated_outputs_are_validated() {
        use nara_dev_protocol::visual_verification::Aov;

        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("shot.png");
        let second_depth = root.path().join("shot.view-2.depth.png");
        let Command::Capture(options, _) = capture(&[
            "--camera", "Main", "--camera", "Detail", "--aov", "3d.depth",
        ])
        .unwrap() else {
            panic!("expected capture");
        };
        assert!(options.output_plan(&out, &[&second_depth]).is_err());
        let plan = options.output_plan(&out, &[]).unwrap();
        assert_eq!(plan.views[0].out.file_name().unwrap(), "shot.png");
        assert_eq!(plan.views[1].out.file_name().unwrap(), "shot.view-2.png");
        assert_eq!(
            plan.views[1].aovs[&Aov::Depth].file_name().unwrap(),
            "shot.view-2.depth.png"
        );
        std::fs::write(second_depth, b"Keep this source file").unwrap();
        assert!(options.output_plan(&out, &[]).is_err());
        assert!(!out.exists());
    }
}
